//! The Docker Engine API, as far as the `docker` command line needs it.
//!
//! Not a second engine: a translation. A request arrives in Docker's
//! vocabulary, is turned into the same `rustainer` commands a person
//! would type, and the answer is put back into Docker's shapes. What
//! that buys is everything already written against that API - the
//! `docker` CLI first, and the tools that speak to its socket.
//!
//! Point a client at it with `DOCKER_HOST=tcp://127.0.0.1:8750`.
//!
//! # What is here
//!
//! `version`, `info`, `ps`, `create`/`start`/`run`, `logs`, `attach`, `wait`, `stop`, `kill`, `restart`, `rm`, `inspect`,
//! `exec`, `run -it` and `exec -it`, `images`, `pull`, `rmi`, `image inspect`,
//! `network ls|create|inspect|rm`, `volume ls|create|inspect|rm`,
//! `build` (the classic builder's protocol, which this server asks for),
//! `events`.
//!
//! # What is not, and is answered as such
//!
//! Anything else gets Docker's own error shape and a 501, naming the
//! request: BuildKit sessions, swarm. A client told plainly that a
//! call is not implemented fails where the problem is.
//!
//! # One difference of kind
//!
//! Docker has `create` and `start` as two steps, and this engine has
//! one. A created container is therefore a note on disk - the request,
//! kept - until it is started, at which point it becomes a `run`.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use rustainer_core::state::{State, Status};
use rustainer_core::supervise::Config;
use rustainer_image::Store;
use serde_json::{Value, json};

use crate::{Server, http};

#[path = "swarm.rs"]
mod swarm;

/// The API version spoken. Clients negotiate down to it.
const API_VERSION: &str = "1.43";

fn send(stream: &mut TcpStream, status: u16, ctype: &str, body: &[u8]) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        501 => "Not Implemented",
        _ => "Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nApi-Version: {API_VERSION}\r\nServer: rustainer\r\n\
         Builder-Version: 1\r\nOstype: linux\r\n\
         Content-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn ok(stream: &mut TcpStream, status: u16, value: &Value) -> std::io::Result<()> {
    send(
        stream,
        status,
        "application/json",
        value.to_string().as_bytes(),
    )
}

fn empty(stream: &mut TcpStream, status: u16) -> std::io::Result<()> {
    send(stream, status, "text/plain", b"")
}

/// Docker's error shape: `{"message": ...}`.
fn fail(stream: &mut TcpStream, status: u16, message: &str) -> std::io::Result<()> {
    ok(stream, status, &json!({ "message": message.trim() }))
}

/// One frame of Docker's multiplexed stream: which output, how long.
fn frame(stream: &mut TcpStream, kind: u8, data: &[u8]) -> std::io::Result<()> {
    if data.is_empty() {
        return Ok(());
    }
    let mut head = [kind, 0, 0, 0, 0, 0, 0, 0];
    head[4..].copy_from_slice(&(data.len() as u32).to_be_bytes());
    stream.write_all(&head)?;
    stream.write_all(data)
}

/// A name, not a flag and not a path: ids and references from a
/// request are placed on a command line and joined to directories.
fn is_name(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-/:@".contains(c))
}

/// What a process started for a client is given as its three streams,
/// and this server's ends of them.
struct Wires {
    child: [OwnedFd; 3],
    input: File,
    out: File,
    /// `None` with a terminal: there is one stream, not two.
    err: Option<File>,
}

/// Containers attached to before they were started: the streams the
/// client is already holding the other end of, waiting for `start`.
static WAITING: Mutex<BTreeMap<String, [OwnedFd; 3]>> = Mutex::new(BTreeMap::new());
/// Live terminals by container or exec id, so a resize can find one.
static TERMINALS: Mutex<BTreeMap<String, File>> = Mutex::new(BTreeMap::new());
/// How many connections are reading each container's output. A `--rm`
/// container is removed by whoever waits on it, and its logs go with
/// it; this is how the remover knows the output has all been sent.
static FOLLOWING: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());

/// One reader of a container's output, counted for as long as it lives.
struct Following(String);

impl Following {
    fn start(id: &str) -> Self {
        *locked(&FOLLOWING).entry(id.to_owned()).or_default() += 1;
        Self(id.to_owned())
    }
}

impl Drop for Following {
    fn drop(&mut self) {
        let mut all = locked(&FOLLOWING);
        if let Some(n) = all.get_mut(&self.0) {
            *n -= 1;
            if *n == 0 {
                all.remove(&self.0);
            }
        }
    }
}

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A terminal, or three pipes.
fn wires(tty: bool) -> std::io::Result<Wires> {
    if tty {
        let pty =
            rustainer_core::pty::open().map_err(|_| std::io::Error::other("allocating a pty"))?;
        // The slave is made to cross an execve. It must cross only the
        // one it is handed to: any other command this server starts
        // meanwhile would keep the terminal open after its session.
        rustix::io::fcntl_setfd(&pty.slave, rustix::io::FdFlags::CLOEXEC)?;
        let child = [pty.slave.try_clone()?, pty.slave.try_clone()?, pty.slave];
        let out = File::from(pty.master);
        return Ok(Wires {
            child,
            input: out.try_clone()?,
            out,
            err: None,
        });
    }
    let (stdin_r, stdin_w) = std::io::pipe()?;
    let (out_r, out_w) = std::io::pipe()?;
    let (err_r, err_w) = std::io::pipe()?;
    Ok(Wires {
        child: [stdin_r.into(), out_w.into(), err_w.into()],
        input: File::from(OwnedFd::from(stdin_w)),
        out: File::from(OwnedFd::from(out_r)),
        err: Some(File::from(OwnedFd::from(err_r))),
    })
}

/// Carry a session until its output ends: what the client types to the
/// process, what the process prints to the client - raw for a
/// terminal, framed when standard error is a stream of its own.
fn relay(stream: &TcpStream, input: File, out: File, err: Option<File>, stdin: bool) {
    if stdin && let Ok(mut from) = stream.try_clone() {
        let mut input = input;
        // Ends when the client stops sending; dropping `input` is then
        // the end-of-file the process reads.
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut from, &mut input);
        });
    } else {
        drop(input);
    }
    let framed = err.is_some();
    // One writer at a time, so two frames never interleave.
    let to = Mutex::new(stream);
    let to = &to;
    std::thread::scope(|scope| {
        let pump = |mut f: File, kind: u8| {
            move || {
                let mut buf = vec![0u8; 32 * 1024];
                // A terminal whose last process has gone reads as an
                // error, a pipe as zero: both are the end.
                while let Ok(n) = f.read(&mut buf)
                    && n > 0
                {
                    let guard = locked(to);
                    let mut s: &TcpStream = &guard;
                    let sent = if framed {
                        let mut head = [kind, 0, 0, 0, 0, 0, 0, 0];
                        head[4..].copy_from_slice(&(n as u32).to_be_bytes());
                        s.write_all(&head).and_then(|()| s.write_all(&buf[..n]))
                    } else {
                        s.write_all(&buf[..n])
                    };
                    if sent.and_then(|()| s.flush()).is_err() {
                        break;
                    }
                }
            }
        };
        if let Some(e) = err {
            scope.spawn(pump(e, 2));
        }
        pump(out, 1)();
    });
}

/// The answer that turns a request's connection into a session's.
fn hijack(stream: &mut TcpStream, req: &http::Request, tty: bool) -> std::io::Result<()> {
    let kind = if tty {
        "raw-stream"
    } else {
        "multiplexed-stream"
    };
    let head = if req.header("upgrade").is_some() {
        format!(
            "HTTP/1.1 101 UPGRADED\r\nContent-Type: application/vnd.docker.{kind}\r\n\
             Connection: Upgrade\r\nUpgrade: tcp\r\n\r\n"
        )
    } else {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.docker.{kind}\r\n\
             Connection: close\r\n\r\n"
        )
    };
    // A session lasts as long as it lasts: the limit on how long a
    // request may take to arrive is not a limit on how long a person
    // may sit at a prompt.
    stream.set_read_timeout(None)?;
    stream.write_all(head.as_bytes())?;
    stream.flush()
}

/// One line of this engine's event log, as Docker would have said it.
fn docker_event(e: &Value) -> Value {
    let kind = e["kind"].as_str().unwrap_or("");
    let (ty, action) = match kind {
        "remove" => ("container", "destroy"),
        "pull" | "push" => ("image", kind),
        "build" | "build-failed" => ("builder", kind),
        "network-create" => ("network", "create"),
        "network-remove" => ("network", "destroy"),
        k if k.starts_with("model-") => ("model", &k[6..]),
        k => ("container", k),
    };
    let id = e["id"].as_str().unwrap_or("");
    let when = e["at"].as_u64().unwrap_or(0);
    let mut attributes = json!({ "name": id });
    // What it exited with, which is what a client following a project
    // prints: killed by a signal is 128 and the signal, as a shell has it.
    if kind == "die" {
        let code = e["detail"]["exit"]
            .as_i64()
            .or(e["detail"]["signal"].as_i64().map(|s| 128 + s))
            .unwrap_or(0);
        attributes["exitCode"] = json!(code.to_string());
    }
    json!({
        "Type": ty, "Action": action, "scope": "local",
        "Actor": { "ID": id, "Attributes": attributes },
        "status": action, "id": id,
        "time": when, "timeNano": when * 1_000_000_000,
    })
}

/// Docker's `filters` query, in both spellings clients send:
/// `{"label":["a=b"]}` and the older `{"label":{"a=b":true}}`.
fn filters(req: &http::Request) -> BTreeMap<String, Vec<String>> {
    let v: Value = req
        .param("filters")
        .and_then(|f| serde_json::from_str(&f).ok())
        .unwrap_or(Value::Null);
    let mut out = BTreeMap::new();
    for (k, vals) in v.as_object().into_iter().flatten() {
        let list: Vec<String> = match vals {
            Value::Array(a) => a
                .iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect(),
            Value::Object(o) => o.keys().cloned().collect(),
            _ => Vec::new(),
        };
        out.insert(k.clone(), list);
    }
    out
}

/// Whether `labels` has what a `label` filter asks: `key`, or `key=value`.
fn has_label(labels: &Value, want: &str) -> bool {
    match want.split_once('=') {
        Some((k, v)) => labels[k].as_str() == Some(v),
        None => labels.get(want).is_some(),
    }
}

/// One filter: its name, and whether an item passes for one value of it.
type Test = (&'static str, fn(&Value, &str) -> bool);

/// Keep what every filter allows. Within one filter any value will do,
/// except labels, where every one asked for must be there; across
/// filters all must hold. Those are Docker's rules, and a client that
/// asks for `project=p` and `service=web` means both. A filter this
/// does not know is refused rather than ignored: ignoring one answers
/// with more than was asked for, and the next call may be a removal.
fn keep(
    items: Vec<Value>,
    filters: &BTreeMap<String, Vec<String>>,
    known: &[Test],
) -> Result<Vec<Value>, String> {
    for k in filters.keys() {
        if !known.iter().any(|(name, _)| name == k) {
            return Err(format!("invalid filter '{k}'"));
        }
    }
    Ok(items
        .into_iter()
        .filter(|item| {
            known.iter().all(|(name, test)| {
                filters.get(*name).is_none_or(|vals| match *name {
                    "label" => vals.iter().all(|v| test(item, v)),
                    _ => vals.is_empty() || vals.iter().any(|v| test(item, v)),
                })
            })
        })
        .collect())
}

/// A name filter is a regular expression in Docker. The ones clients
/// send are a name, sometimes anchored: `^/name$`.
// ponytail: anchors and substrings only; a regex crate if anyone sends more.
fn name_matches(name: &str, want: &str) -> bool {
    let name = name.trim_start_matches('/');
    let core = want.trim_start_matches('^').trim_end_matches('$');
    let core = core.trim_start_matches('/');
    match (want.starts_with('^'), want.ends_with('$')) {
        (true, true) => name == core,
        (true, false) => name.starts_with(core),
        (false, true) => name.ends_with(core),
        (false, false) => name.contains(core),
    }
}

const BY_LABEL: Test = ("label", |i, v| has_label(&i["Labels"], v));

/// `a*b` against a name: `*` is any run of characters, nothing else is
/// special. What `images --filter reference=` is given.
fn glob(pattern: &str, name: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == name,
        Some((head, rest)) => name.strip_prefix(head).is_some_and(|tail| {
            (0..=tail.len()).any(|i| tail.is_char_boundary(i) && glob(rest, &tail[i..]))
        }),
    }
}

/// An image's name without its tag or digest.
fn repository(name: &str) -> &str {
    let name = name.split('@').next().unwrap_or(name);
    match name.rsplit_once(':') {
        Some((repo, tag)) if !tag.contains('/') => repo,
        _ => name,
    }
}

/// Seconds since 1970 for a time written `2024-05-01T10:20:30...`, or 0.
fn unix_of(time: &str) -> u64 {
    let n = |r: std::ops::Range<usize>| time.get(r).and_then(|t| t.parse::<i64>().ok());
    let (Some(y), Some(m), Some(d)) = (n(0..4), n(5..7), n(8..10)) else {
        return 0;
    };
    let (h, mi, sec) = (
        n(11..13).unwrap_or(0),
        n(14..16).unwrap_or(0),
        n(17..19).unwrap_or(0),
    );
    // Days-from-civil, the inverse of what `rfc3339` does.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86400 + h * 3600 + mi * 60 + sec).unwrap_or(0)
}

/// The moment an `until` filter names, in seconds since 1970: a time
/// (`2024-05-01T10:00:00`, or seconds), or how long ago (`36h`,
/// `1h30m`). `None` for anything else, which is refused.
fn until_of(value: &str, now: u64) -> Option<u64> {
    if let Ok(at) = value.parse::<u64>() {
        return Some(at);
    }
    if value.contains('-') {
        return Some(unix_of(value)).filter(|at| *at > 0);
    }
    let (mut ago, mut digits) = (0u64, String::new());
    for c in value.chars() {
        let unit = match c {
            '0'..='9' => {
                digits.push(c);
                continue;
            }
            's' => 1,
            'm' => 60,
            'h' => 3600,
            _ => return None,
        };
        ago = ago.checked_add(digits.parse::<u64>().ok()?.checked_mul(unit)?)?;
        digits.clear();
    }
    digits.is_empty().then(|| now.saturating_sub(ago))
}

/// `user:password` from the `X-Registry-Auth` a client sends: base64 of
/// a JSON document with both, or an identity token this does not speak.
fn registry_auth(req: &http::Request) -> Option<String> {
    let doc = unbase64(
        &req.header("x-registry-auth")?
            .replace('-', "+")
            .replace('_', "/"),
    )?;
    let a: Value = serde_json::from_slice(&doc).ok()?;
    let user = a["username"].as_str().filter(|u| !u.is_empty())?;
    Some(format!("{user}:{}", a["password"].as_str().unwrap_or("")))
}

/// What a note asked to have mounted, as Docker lists mounts. A source
/// that is not a path is a volume's name.
fn mounts_of(note: Option<&Value>) -> Value {
    let Some(note) = note else {
        return json!([]);
    };
    let host = &note["HostConfig"];
    let mut out = Vec::new();
    let mut add = |src: &str, dst: &str, rw: bool| {
        out.push(if src.starts_with('/') {
            json!({ "Type": "bind", "Source": src, "Destination": dst, "RW": rw })
        } else {
            json!({ "Type": "volume", "Name": src, "Source": src, "Driver": "local",
                    "Destination": dst, "RW": rw })
        });
    };
    for b in host["Binds"].as_array().into_iter().flatten() {
        let mut parts = b.as_str().unwrap_or("").split(':');
        if let (Some(src), Some(dst)) = (parts.next(), parts.next()) {
            add(src, dst, parts.next() != Some("ro"));
        }
    }
    for m in host["Mounts"].as_array().into_iter().flatten() {
        if m["Type"] == "tmpfs" {
            continue;
        }
        if let (Some(src), Some(dst)) = (m["Source"].as_str(), m["Target"].as_str()) {
            add(src, dst, m["ReadOnly"] != true);
        }
    }
    Value::Array(out)
}

/// The network a container is on, by the name it was asked for.
fn network_of(cfg: Option<&Config>, note: Option<&Value>) -> String {
    cfg.and_then(|c| c.network.as_ref().map(|n| n.name.clone()))
        .or_else(|| {
            let mode = note?["HostConfig"]["NetworkMode"].as_str()?;
            (!matches!(mode, "" | "default")).then(|| mode.to_owned())
        })
        .unwrap_or_else(|| "bridge".into())
}

/// A container's id as Docker's clients expect one: 64 hex digits, of
/// which they show, and slice off, the first twelve. This engine's own
/// id is the name. A container made through this API was given a
/// random id in its note, which stays with it through a rename; one
/// made at the command line has no note, and its id is its name
/// spelled in hex.
fn docker_id(name: &str, note: Option<&Value>) -> String {
    if let Some(id) = note.and_then(|n| n["Id"].as_str()) {
        return id.to_owned();
    }
    let hex: String = name.bytes().map(|b| format!("{b:02x}")).collect();
    format!("{hex:0<64}")
}

/// Every network a container is on, as Docker lists them: the first,
/// and any it was added to - from its configuration once it has
/// started, and from its note before.
fn networks_of(cfg: Option<&Config>, note: Option<&Value>) -> Value {
    let first = network_of(cfg, note);
    let mut out = serde_json::Map::new();
    let ip = cfg.and_then(|c| c.ip.clone()).unwrap_or_default();
    let aliases = cfg.map(|c| c.aliases.clone()).unwrap_or_default();
    // Where it leads and how wide it is, for a network that has both.
    let shape = |n: &rustainer_core::net::Network| (n.gateway.to_string(), n.prefix);
    let (gateway, prefix) = match cfg {
        Some(c) if c.bridge => shape(&c.network.clone().unwrap_or_default()),
        _ => (String::new(), 0),
    };
    out.insert(
        first.clone(),
        json!({ "NetworkID": first, "IPAddress": ip, "Aliases": aliases,
                "Gateway": gateway, "IPPrefixLen": prefix }),
    );
    match cfg {
        Some(c) => {
            for a in &c.extra_networks {
                out.insert(
                    a.network.name.clone(),
                    json!({ "NetworkID": a.network.name, "IPAddress": a.ip, "Aliases": aliases,
                            "Gateway": shape(&a.network).0, "IPPrefixLen": shape(&a.network).1 }),
                );
            }
        }
        None => {
            for e in note
                .and_then(|n| n["ExtraNetworks"].as_array())
                .into_iter()
                .flatten()
            {
                if let Some(name) = e["Name"].as_str() {
                    out.insert(
                        name.to_owned(),
                        json!({ "NetworkID": name, "IPAddress": "", "Aliases": e["Aliases"] }),
                    );
                }
            }
        }
    }
    Value::Object(out)
}

/// The labels of a note, or none.
fn labels_of(note: Option<&Value>) -> Value {
    note.map(|n| n["Labels"].clone())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// Base64, for the one header Docker sends a JSON document in.
fn base64(bytes: &[u8]) -> String {
    const SET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(SET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Base64 read back. `None` for anything that is not it.
fn unbase64(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_end_matches('=');
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = acc << 6 | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    // Whole bytes only: one character left over is not an encoding.
    (text.len() % 4 != 1).then_some(out)
}

/// Where the last `n` lines of `bytes` begin.
/// When a log's bytes arrived: the `offset usec` pairs the supervisor
/// keeps beside it, ascending. Empty for a log that has none.
// ponytail: the whole index, read again for each use. One line a tenth
// of a second at most; read its tail only if a log runs for months.
fn log_times(log: &std::path::Path) -> Vec<(u64, u64)> {
    let mut idx = log.as_os_str().to_owned();
    idx.push(".idx");
    std::fs::read_to_string(idx)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let (o, t) = l.split_once(' ')?;
            Some((o.parse().ok()?, t.parse().ok()?))
        })
        .collect()
}

/// A moment a client names in seconds, with or without a fraction, as
/// microseconds. Zero, which is how "not asked" is sent, is `None`.
fn micros(seconds: Option<String>) -> Option<u64> {
    let s = seconds?.parse::<f64>().ok().filter(|s| *s > 0.0)?;
    Some((s * 1e6) as u64)
}

/// A line of a log with the time it was written in front, as `docker
/// logs -t` shows it.
fn stamped(times: &[(u64, u64)], offset: u64, line: &[u8]) -> Vec<u8> {
    let i = times.partition_point(|(o, _)| *o <= offset);
    let usec = if i > 0 { times[i - 1].1 } else { 0 };
    let secs = rfc3339(usec / 1_000_000);
    let mut out = format!(
        "{}.{:06}000Z ",
        secs.trim_end_matches('Z'),
        usec % 1_000_000
    )
    .into_bytes();
    out.extend_from_slice(line);
    out
}

fn tail_start(bytes: &[u8], n: usize) -> usize {
    if n == 0 {
        return bytes.len();
    }
    // A final newline ends the last line; it does not start another.
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    body.iter()
        .enumerate()
        .rev()
        .filter(|(_, b)| **b == b'\n')
        .nth(n - 1)
        .map_or(0, |(i, _)| i + 1)
}

fn truthy(v: Option<String>) -> bool {
    matches!(v.as_deref(), Some("1" | "true" | "True"))
}

/// The architecture as Docker and image manifests spell it.
fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

fn rfc3339(secs: u64) -> String {
    // Civil-from-days, so no clock crate is needed for one timestamp.
    let (days, rem) = (secs / 86400, secs % 86400);
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (
        doy - (153 * mp + 2) / 5 + 1,
        if mp < 10 { mp + 3 } else { mp - 9 },
    );
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

impl Server {
    /// What the Docker API keeps doing between requests: see
    /// `swarm_watch`. Never returns.
    pub(crate) fn docker_watch(&self) {
        self.swarm_watch();
    }

    /// Answer `req` if it is a Docker Engine API request; `None` if it
    /// is one of this server's own.
    pub(crate) fn docker(
        &self,
        stream: &mut TcpStream,
        req: &http::Request,
    ) -> Option<std::io::Result<()>> {
        // `/v1.43/containers/json` and `/containers/json` are the same.
        let versioned = req
            .path
            .strip_prefix("/v")
            .and_then(|r| r.split_once('/'))
            .filter(|(v, _)| v.split('.').all(|n| n.parse::<u32>().is_ok()))
            .map(|(_, rest)| rest);
        let path = versioned.unwrap_or(req.path.trim_start_matches('/'));
        let mut parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        let first = parts.first().copied().unwrap_or("");
        // A container is asked for by name, by id, or by the start of
        // its id. From here on it is its name.
        let named = match parts.as_slice() {
            ["containers", token, ..] => self.resolve(token),
            _ => None,
        };
        if let Some(name) = &named {
            parts[1] = name;
        }
        let ours = [
            "_ping",
            "version",
            "info",
            "containers",
            "commit",
            "grpc",
            "session",
            "swarm",
            "nodes",
            "services",
            "tasks",
            "secrets",
            "configs",
            "distribution",
            "build",
            "events",
            "images",
            "exec",
            "networks",
            "volumes",
        ];
        if versioned.is_none() && !ours.contains(&first) {
            return None;
        }
        // Everything past the first word is a name or a fixed verb.
        if let Some(bad) = parts.iter().skip(1).find(|p| !is_name(p)) {
            return Some(fail(stream, 400, &format!("not a valid name: {bad}")));
        }
        Some(match (req.method.as_str(), parts.as_slice()) {
            ("GET" | "HEAD", ["_ping"]) => send(stream, 200, "text/plain", b"OK"),
            (
                _,
                [
                    "swarm" | "nodes" | "services" | "tasks" | "secrets" | "configs"
                    | "distribution",
                    ..,
                ],
            ) => self.swarm_route(stream, req, &parts),
            ("POST", ["build"]) => self.docker_build(stream, req),
            // BuildKit: what `docker build` speaks since it became
            // `docker buildx build`. Both are HTTP/2 from here on.
            ("POST", ["grpc" | "session"]) => {
                let upgrade = "HTTP/1.1 101 Switching Protocols\r\n\
                               Connection: Upgrade\r\nUpgrade: h2c\r\n\r\n";
                let begun = stream
                    .set_read_timeout(None)
                    .and_then(|()| stream.write_all(upgrade.as_bytes()))
                    .and_then(|()| stream.flush());
                if let Err(e) = begun {
                    return Some(Err(e));
                }
                // Either way the connection is over when this returns;
                // how it ended is the client's business by then.
                let _ = match parts[0] {
                    "grpc" => crate::buildkit::serve(
                        stream,
                        crate::buildkit::Engine {
                            exe: self.exe.clone(),
                            root_arg: self.root_arg.clone(),
                        },
                    ),
                    _ => crate::buildkit::session(
                        stream,
                        req.header("x-docker-expose-session-uuid").unwrap_or(""),
                    ),
                };
                Ok(())
            }
            ("GET", ["events"]) => self.docker_events(stream, req),
            ("GET", ["version"]) => ok(stream, 200, &self.docker_version()),
            ("GET", ["info"]) => ok(stream, 200, &self.docker_info()),
            ("GET", ["containers", "json"]) => {
                let mut f = filters(req);
                // `-n 3`, `-l`: the newest few, whatever their state.
                let limit = req
                    .param("limit")
                    .and_then(|l| l.parse::<usize>().ok())
                    .filter(|n| *n > 0);
                // Asking for a status is asking for the stopped ones too.
                let all = truthy(req.param("all")) || f.contains_key("status") || limit.is_some();
                let mut items = self.docker_ps(all);
                // Made before, or since, a container that is named.
                for (key, newer) in [("before", false), ("since", true)] {
                    let Some(named) = f.remove(key) else {
                        continue;
                    };
                    let asked = named.first().map(String::as_str).unwrap_or("");
                    let at = self.resolve(asked).and_then(|n| {
                        let name = json!(format!("/{n}"));
                        let all = self.docker_ps(true);
                        all.iter().find(|c| c["Names"][0] == name)?["Created"].as_u64()
                    });
                    let Some(at) = at else {
                        return Some(fail(stream, 404, &format!("No such container: {asked}")));
                    };
                    items.retain(|c| {
                        c["Created"]
                            .as_u64()
                            .is_some_and(|c| if newer { c > at } else { c < at })
                    });
                }
                let listed = keep(
                    items,
                    &f,
                    &[
                        BY_LABEL,
                        ("name", |c, v| {
                            name_matches(c["Names"][0].as_str().unwrap_or(""), v)
                        }),
                        ("id", |c, v| {
                            c["Id"].as_str().is_some_and(|i| i.starts_with(v))
                        }),
                        ("status", |c, v| c["State"] == *v),
                        ("health", |c, v| c["Health"]["Status"] == *v),
                        ("ancestor", |c, v| {
                            let image = c["Image"].as_str().unwrap_or("");
                            image == v || repository(image) == v
                        }),
                        ("network", |c, v| {
                            c["NetworkSettings"]["Networks"].get(v).is_some()
                        }),
                        ("volume", |c, v| {
                            c["Mounts"].as_array().into_iter().flatten().any(|m| {
                                m["Name"] == *v || m["Destination"] == *v || m["Source"] == *v
                            })
                        }),
                        ("exited", |c, v| {
                            c["State"] == "exited" && c["Status"] == format!("Exited ({v})")
                        }),
                        ("publish", |c, v| {
                            let port = v.split('/').next().and_then(|p| p.parse::<u64>().ok());
                            port.is_some()
                                && c["Ports"].as_array().into_iter().flatten().any(|p| {
                                    p["PublicPort"].as_u64() == port
                                        || p["PrivatePort"].as_u64() == port
                                })
                        }),
                    ],
                );
                match listed {
                    Ok(mut l) => {
                        if let Some(n) = limit {
                            l.sort_by_key(|c| std::cmp::Reverse(c["Created"].as_u64()));
                            l.truncate(n);
                        }
                        // `-s`: asked for, because it is a walk of files.
                        if truthy(req.param("size")) {
                            for c in &mut l {
                                let name = c["Names"][0].as_str().unwrap_or("").to_owned();
                                let (rw, root) = self.sizes(name.trim_start_matches('/'));
                                c["SizeRw"] = json!(rw);
                                c["SizeRootFs"] = json!(root);
                            }
                        }
                        ok(stream, 200, &Value::Array(l))
                    }
                    Err(e) => fail(stream, 400, &e),
                }
            }
            ("POST", ["containers", "create"]) => self.docker_create(stream, req),
            ("POST", ["containers", id, "start"]) => self.docker_start(stream, id),
            // Created and never started: already stopped, which is not
            // an error - a client tidying up goes on to remove it.
            ("POST", ["containers", id, "stop"])
                if State::load(&self.paths, id).is_err() && self.read_note(id).is_some() =>
            {
                empty(stream, 304)
            }
            ("POST", ["containers", id, "stop"]) => {
                let t = self.stop_time(req, id);
                self.docker_simple(stream, id, &["stop", "--time", &t, id])
            }
            ("POST", ["containers", id, "kill"]) => {
                let signal = req
                    .param("signal")
                    .filter(|s| {
                        !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '+')
                    })
                    .unwrap_or_else(|| "KILL".into());
                let running = State::load(&self.paths, id).is_ok_and(|st| {
                    matches!(st.observed_status(), Status::Running | Status::Created)
                });
                if !running {
                    return Some(fail(stream, 409, &format!("Container {id} is not running")));
                }
                self.docker_simple(stream, id, &["kill", "--signal", &signal, id])
            }
            ("POST", ["containers", id, "restart"]) => {
                let t = self.stop_time(req, id);
                self.docker_simple(stream, id, &["restart", "--time", &t, id])
            }
            ("POST", ["containers", id, "wait"]) => self.docker_wait(
                stream,
                id,
                req.param("condition").as_deref() == Some("removed"),
            ),
            ("POST", ["containers", id, "attach"]) => self.docker_attach(stream, req, id),
            ("POST", ["containers" | "exec", id, "resize"]) => {
                let size = |k| req.param(k).and_then(|v| v.parse::<u16>().ok());
                if let (Some(h), Some(w)) = (size("h"), size("w")) {
                    let key = match parts[0] {
                        "exec" => format!("exec-{id}"),
                        _ => (*id).to_owned(),
                    };
                    if let Some(t) = locked(&TERMINALS).get(&key)
                        && let Ok(fd) = t.try_clone()
                    {
                        let _ = rustainer_core::pty::set_size(&fd.into(), h, w);
                    }
                }
                empty(stream, 200)
            }
            ("POST", ["containers", id, "rename"]) => {
                let new = req.param("name").unwrap_or_default();
                let new = new.trim_start_matches('/');
                if !is_name(new) || new.contains(['/', ':', '@']) {
                    fail(stream, 400, &format!("not a valid container name: {new}"))
                } else if self.paths.dir(new).exists() || self.note_path(new).exists() {
                    fail(
                        stream,
                        409,
                        &format!("the name \"/{new}\" is already in use"),
                    )
                } else if self.paths.dir(id).exists() {
                    // Started once: the engine's own rename, which
                    // refuses a container that is running and says why.
                    let (code, _, err) = self.capture(&["rename", id, new]);
                    match code {
                        0 => {
                            let _ = std::fs::rename(self.note_path(id), self.note_path(new));
                            empty(stream, 204)
                        }
                        _ => fail(stream, 409, &String::from_utf8_lossy(&err)),
                    }
                } else if std::fs::rename(self.note_path(id), self.note_path(new)).is_ok() {
                    empty(stream, 204)
                } else {
                    fail(stream, 404, &format!("No such container: {id}"))
                }
            }
            ("POST", ["containers", id, "update"]) => {
                if !self.paths.dir(id).exists() {
                    return Some(fail(stream, 404, &format!("No such container: {id}")));
                }
                let want: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                let mut args: Vec<String> = vec!["update".into()];
                if let Some(m) = want["Memory"].as_u64().filter(|m| *m > 0) {
                    args.extend(["--memory".into(), m.to_string()]);
                }
                // CPUs come as billionths of one, or as a quota and a period.
                let cpus = want["NanoCpus"]
                    .as_u64()
                    .filter(|n| *n > 0)
                    .map(|n| n as f64 / 1e9)
                    .or_else(|| {
                        let quota = want["CpuQuota"].as_i64().filter(|q| *q > 0)?;
                        let period = want["CpuPeriod"]
                            .as_i64()
                            .filter(|p| *p > 0)
                            .unwrap_or(100_000);
                        Some(quota as f64 / period as f64)
                    });
                if let Some(c) = cpus {
                    args.extend(["--cpus".into(), c.to_string()]);
                }
                if let Some(p) = want["PidsLimit"].as_i64().filter(|p| *p > 0) {
                    args.extend(["--pids-limit".into(), p.to_string()]);
                }
                match want["RestartPolicy"]["Name"].as_str().unwrap_or("") {
                    "" => {}
                    "on-failure" => {
                        let policy = match want["RestartPolicy"]["MaximumRetryCount"].as_u64() {
                            Some(n) if n > 0 => format!("on-failure:{n}"),
                            _ => "on-failure".to_owned(),
                        };
                        args.extend(["--restart".into(), policy]);
                    }
                    name => args.extend(["--restart".into(), name.to_owned()]),
                }
                if args.len() == 1 {
                    return Some(fail(
                        stream,
                        400,
                        "rustainer updates a container's memory, CPUs, pids limit and restart policy; \
                         none of those was asked for",
                    ));
                }
                args.push((*id).to_owned());
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                let (code, _, err) = self.capture(&args);
                let said = String::from_utf8_lossy(&err);
                match code {
                    // What it said and still did is a warning.
                    0 => ok(
                        stream,
                        200,
                        &json!({ "Warnings": said.lines().filter(|l| !l.trim().is_empty()).collect::<Vec<_>>() }),
                    ),
                    _ => fail(stream, 409, &said),
                }
            }
            ("POST", ["containers", id, "pause"]) => self.docker_simple(stream, id, &["pause", id]),
            ("POST", ["containers", id, "unpause"]) => {
                let paused = State::load(&self.paths, id)
                    .ok()
                    .and_then(|st| st.init_pid)
                    .is_some_and(|p| rustainer_core::cgroup::frozen(p, id));
                if !paused {
                    return Some(fail(stream, 409, &format!("Container {id} is not paused")));
                }
                self.docker_simple(stream, id, &["unpause", id])
            }
            ("GET" | "HEAD" | "PUT", ["containers", id, "archive"]) => {
                self.docker_archive(stream, req, id)
            }
            ("GET", ["containers", id, "changes"]) => {
                if !self.paths.dir(id).exists() {
                    return Some(fail(stream, 404, &format!("No such container: {id}")));
                }
                let (code, out, err) = self.capture(&["diff", id]);
                if code != 0 {
                    return Some(fail(stream, 500, &String::from_utf8_lossy(&err)));
                }
                let changes: Vec<Value> = String::from_utf8_lossy(&out)
                    .lines()
                    .filter_map(|l| l.split_once(' '))
                    .map(|(kind, path)| {
                        let kind = match kind {
                            "A" => 1,
                            "D" => 2,
                            _ => 0,
                        };
                        json!({ "Path": path, "Kind": kind })
                    })
                    .collect();
                ok(stream, 200, &Value::Array(changes))
            }
            ("GET", ["containers", id, "export"]) => {
                if !self.paths.dir(id).exists() {
                    return Some(fail(stream, 404, &format!("No such container: {id}")));
                }
                self.docker_tar_from(stream, &["export", id], "")
            }
            ("GET", ["containers", id, "stats"]) => self.docker_stats(stream, req, id),
            ("GET", ["containers", id, "top"]) => match self.docker_top(id) {
                Some(v) => ok(stream, 200, &v),
                None => fail(stream, 409, &format!("container {id} is not running")),
            },
            ("GET", ["containers", id, "logs"]) => {
                let follow = truthy(req.param("follow"));
                self.docker_follow(stream, req, id, follow, true)
            }
            ("GET", ["containers", id, "json"]) => match self.docker_inspect(id) {
                Some(mut v) => {
                    if truthy(req.param("size")) {
                        let (rw, root) = self.sizes(id);
                        v["SizeRw"] = json!(rw);
                        v["SizeRootFs"] = json!(root);
                    }
                    ok(stream, 200, &v)
                }
                None => fail(stream, 404, &format!("No such container: {id}")),
            },
            ("DELETE", ["containers", id]) => self.docker_rm(stream, req, id),
            ("POST", ["containers", id, "exec"]) => self.docker_exec_create(stream, req, id),
            ("POST", ["exec", id, "start"]) => self.docker_exec_start(stream, req, id),
            ("GET", ["exec", id, "json"]) => match self.read_note(&format!("exec-{id}")) {
                Some(e) => ok(
                    stream,
                    200,
                    &json!({ "ID": id, "Running": false, "ExitCode": e["ExitCode"],
                             "ContainerID": e["Container"].as_str().map(|c| {
                                 docker_id(c, self.read_note(c).as_ref())
                             }) }),
                ),
                None => fail(stream, 404, &format!("No such exec instance: {id}")),
            },
            ("GET", ["images", "get"]) => {
                let names: Vec<String> = req
                    .query
                    .split('&')
                    .filter_map(|kv| kv.strip_prefix("names="))
                    .map(http::percent_decode)
                    .collect();
                self.docker_save(stream, &names)
            }
            ("GET", ["images", rest @ .., "get"]) if !rest.is_empty() => {
                self.docker_save(stream, &[rest.join("/")])
            }
            ("POST", ["images", "load"]) => {
                use std::process::Stdio;
                let mut cmd = std::process::Command::new(&self.exe);
                if let Some(root) = &self.root_arg {
                    cmd.arg("--root").arg(root);
                }
                let child = cmd
                    .arg("load")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn();
                let done = child.and_then(|mut c| {
                    if let Some(mut stdin) = c.stdin.take() {
                        let _ = req.send_body(&mut stdin);
                    }
                    c.wait_with_output()
                });
                match done {
                    Ok(o) if o.status.success() => {
                        let said = String::from_utf8_lossy(&o.stdout);
                        let body: String = said
                            .lines()
                            .map(|l| format!("{}\n", json!({ "stream": format!("{l}\n") })))
                            .collect();
                        send(stream, 200, "application/json", body.as_bytes())
                    }
                    Ok(o) => fail(stream, 400, &String::from_utf8_lossy(&o.stderr)),
                    Err(e) => Err(e),
                }
            }
            ("POST", ["commit"]) => {
                let container = req.param("container").unwrap_or_default();
                let Some(name) = self.resolve(&container) else {
                    return Some(fail(
                        stream,
                        404,
                        &format!("No such container: {container}"),
                    ));
                };
                let image = match (req.param("repo"), req.param("tag")) {
                    (Some(r), Some(t)) if !t.is_empty() => format!("{r}:{t}"),
                    (Some(r), _) => r,
                    _ => String::new(),
                };
                if !is_name(&image) {
                    return Some(fail(stream, 400, "a name for the image is required"));
                }
                // `--change=...` as one word each: an instruction is
                // free text, and must not be read as a flag.
                let changes: Vec<String> = req
                    .query
                    .split('&')
                    .filter_map(|kv| kv.strip_prefix("changes="))
                    .map(|c| format!("--change={}", http::percent_decode(c)))
                    .collect();
                let mut args = vec!["commit"];
                args.extend(changes.iter().map(String::as_str));
                args.extend([name.as_str(), image.as_str()]);
                let (code, out, err) = self.capture(&args);
                match code {
                    0 => ok(
                        stream,
                        201,
                        &json!({ "Id": String::from_utf8_lossy(&out).trim() }),
                    ),
                    _ => fail(stream, 409, &String::from_utf8_lossy(&err)),
                }
            }
            ("GET", ["images", "json"]) => {
                let listed = keep(
                    self.docker_images(),
                    &filters(req),
                    &[
                        BY_LABEL,
                        // Every image here has a name, so none dangles.
                        ("dangling", |_, v| v == "false" || v == "0"),
                        ("reference", |i, v| {
                            // As it is stored, and as it is typed:
                            // `alpine` for `docker.io/library/alpine`.
                            let full = i["RepoTags"][0].as_str().unwrap_or("");
                            let hub = full.strip_prefix("docker.io/").unwrap_or(full);
                            [full, hub, hub.strip_prefix("library/").unwrap_or(hub)]
                                .iter()
                                .any(|n| glob(v, n) || glob(v, repository(n)))
                        }),
                    ],
                );
                match listed {
                    Ok(l) => ok(stream, 200, &Value::Array(l)),
                    Err(e) => fail(stream, 400, &e),
                }
            }
            ("POST", ["images", "create"]) => self.docker_pull(stream, req),
            // `docker login`: the registry is asked whether it accepts
            // them. Nothing is kept here - the client keeps them, and
            // sends them with each pull and push.
            ("POST", ["auth"]) => {
                let a: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                let creds = format!(
                    "{}:{}",
                    a["username"].as_str().unwrap_or(""),
                    a["password"].as_str().unwrap_or("")
                );
                let server = a["serveraddress"].as_str().unwrap_or("");
                match rustainer_image::registry::check_login(server, &creds) {
                    Ok(()) => ok(
                        stream,
                        200,
                        &json!({ "Status": "Login Succeeded", "IdentityToken": "" }),
                    ),
                    Err(e) => fail(stream, 401, &e),
                }
            }
            ("GET", ["images", "search"]) => {
                let limit = req
                    .param("limit")
                    .and_then(|l| l.parse().ok())
                    .unwrap_or(25);
                let term = req.param("term").unwrap_or_default();
                match rustainer_image::registry::hub_search(&term, limit) {
                    Ok(found) => ok(stream, 200, &Value::Array(found)),
                    Err(e) => fail(stream, 500, &e),
                }
            }
            ("POST", ["images", "prune"]) => self.docker_prune(stream, req, "images"),
            // No build cache apart from the images: nothing to remove.
            ("POST", ["build", "prune"]) => ok(
                stream,
                200,
                &json!({ "CachesDeleted": [], "SpaceReclaimed": 0 }),
            ),
            ("POST", ["containers", "prune"]) => self.docker_prune(stream, req, "containers"),
            ("POST", ["volumes", "prune"]) => self.docker_prune(stream, req, "volumes"),
            ("POST", ["networks", "prune"]) => self.docker_prune(stream, req, "networks"),
            ("GET", ["system", "df"]) => {
                let images = self.docker_images();
                let size: u64 = images.iter().filter_map(|i| i["Size"].as_u64()).sum();
                let volumes: Vec<Value> = self
                    .docker_volumes()
                    .into_iter()
                    .map(|mut v| {
                        // Not measured: walking every volume to answer
                        // a question about disk is its own disk load.
                        v["UsageData"] = json!({ "Size": -1, "RefCount": -1 });
                        v
                    })
                    .collect();
                ok(
                    stream,
                    200,
                    &json!({
                        "LayersSize": size, "Images": images,
                        "Containers": self.docker_ps(true), "Volumes": volumes,
                        "BuildCache": [],
                    }),
                )
            }
            ("POST", ["images", rest @ .., "tag"]) if !rest.is_empty() => {
                let source = rest.join("/");
                let target = match (req.param("repo"), req.param("tag")) {
                    (Some(r), Some(t)) if !t.is_empty() => format!("{r}:{t}"),
                    (Some(r), _) => r,
                    _ => String::new(),
                };
                if !is_name(&target) {
                    return Some(fail(
                        stream,
                        400,
                        "a name to tag the image with is required",
                    ));
                }
                let (code, _, err) = self.capture(&["tag", &source, &target]);
                let err = String::from_utf8_lossy(&err);
                match code {
                    0 => empty(stream, 201),
                    _ if err.contains("no image") => {
                        fail(stream, 404, &format!("No such image: {source}"))
                    }
                    _ => fail(stream, 400, &err),
                }
            }
            ("POST", ["images", rest @ .., "push"]) if !rest.is_empty() => {
                self.docker_push(stream, req, &rest.join("/"))
            }
            ("GET", ["images", rest @ .., "history"]) if !rest.is_empty() => {
                let name = rest.join("/");
                let store = Store::new(Store::default_root());
                let Some(config) = store
                    .config_json(&name)
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                else {
                    return Some(fail(stream, 404, &format!("No such image: {name}")));
                };
                let id = store.local(&name).map(|i| i.digest).unwrap_or_default();
                // Newest first, as Docker lists it; only the newest is
                // an image anyone can name.
                let mut steps: Vec<Value> = config["history"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|h| {
                        json!({
                            "Id": "<missing>", "Created": 0,
                            "CreatedBy": h["created_by"].as_str().unwrap_or(""),
                            "Tags": null, "Size": 0,
                            "Comment": h["comment"].as_str().unwrap_or(""),
                        })
                    })
                    .collect();
                // An image whose config tells no history still has layers.
                if steps.is_empty() {
                    for _ in config["rootfs"]["diff_ids"]
                        .as_array()
                        .into_iter()
                        .flatten()
                    {
                        steps.push(json!({ "Id": "<missing>", "Created": 0, "CreatedBy": "",
                                           "Tags": null, "Size": 0, "Comment": "" }));
                    }
                }
                steps.reverse();
                if let Some(top) = steps.first_mut() {
                    top["Id"] = json!(id);
                    top["Tags"] = json!([name]);
                }
                ok(stream, 200, &Value::Array(steps))
            }
            ("GET", ["images", rest @ .., "json"]) if !rest.is_empty() => {
                let name = rest.join("/");
                match self.docker_image_inspect(&name) {
                    Some(v) => ok(stream, 200, &v),
                    None => fail(stream, 404, &format!("No such image: {name}")),
                }
            }
            ("DELETE", ["images", rest @ ..]) if !rest.is_empty() => {
                let name = rest.join("/");
                // An image a container was made from is kept unless
                // forced - and one a running container was made from
                // is kept even then, as Docker keeps it. Only when this
                // is the image's last name: another still holds it.
                let store = Store::new(Store::default_root());
                if let Some(image) = store.local(&name) {
                    let names = store
                        .list()
                        .unwrap_or_default()
                        .iter()
                        .filter(|(_, d)| d.trim() == image.digest)
                        .count();
                    let users: Vec<(String, bool)> = self
                        .docker_ps(true)
                        .iter()
                        .filter(|c| {
                            c["Image"]
                                .as_str()
                                .and_then(|i| store.local(i))
                                .is_some_and(|i| i.digest == image.digest)
                        })
                        .map(|c| {
                            let who = c["Names"][0].as_str().unwrap_or("").trim_start_matches('/');
                            (
                                who.to_owned(),
                                c["State"] == "running" || c["State"] == "paused",
                            )
                        })
                        .collect();
                    let forced = truthy(req.param("force"));
                    if let Some((who, running)) = users
                        .iter()
                        .find(|(_, running)| names <= 1 && (*running || !forced))
                    {
                        let why = match running {
                            true => format!(
                                "conflict: unable to remove {name} (cannot be forced) - image is being used by running container {who}"
                            ),
                            false => format!(
                                "conflict: unable to remove {name} (must be forced) - image is being used by stopped container {who}"
                            ),
                        };
                        return Some(fail(stream, 409, &why));
                    }
                }
                let (code, _, err) = self.capture(&["rmi", &name]);
                match code {
                    0 => ok(stream, 200, &json!([{ "Untagged": name }])),
                    _ => fail(stream, 404, &String::from_utf8_lossy(&err)),
                }
            }
            ("GET", ["networks"]) => {
                let listed = keep(
                    self.docker_networks(),
                    &filters(req),
                    &[
                        BY_LABEL,
                        ("name", |n, v| {
                            name_matches(n["Name"].as_str().unwrap_or(""), v)
                        }),
                        ("id", |n, v| {
                            n["Id"].as_str().is_some_and(|i| i.starts_with(v))
                        }),
                        ("driver", |n, v| n["Driver"] == *v),
                        ("scope", |n, v| n["Scope"] == *v),
                        ("type", |n, v| {
                            let builtin =
                                matches!(n["Name"].as_str(), Some("bridge" | "host" | "none"));
                            builtin == (v == "builtin")
                        }),
                    ],
                );
                match listed {
                    Ok(l) => ok(stream, 200, &Value::Array(l)),
                    Err(e) => fail(stream, 400, &e),
                }
            }
            ("GET", ["networks", name]) => {
                match self
                    .docker_networks()
                    .into_iter()
                    .find(|n| n["Name"] == *name)
                {
                    Some(mut n) => {
                        // Who is on it, which only an inspect is asked.
                        let mut on = serde_json::Map::new();
                        // An address with its prefix, which is how a
                        // client parses it.
                        let prefix = n["IPAM"]["Config"][0]["Subnet"]
                            .as_str()
                            .and_then(|s| s.split('/').nth(1))
                            .map_or_else(
                                || rustainer_core::net::SUBNET_PREFIX.to_string(),
                                str::to_owned,
                            );
                        for c in self.docker_ps(false) {
                            let at = &c["NetworkSettings"]["Networks"][*name];
                            if let (Some(id), Some(ip)) = (
                                c["Id"].as_str(),
                                at["IPAddress"].as_str().filter(|ip| !ip.is_empty()),
                            ) {
                                on.insert(
                                    id.to_owned(),
                                    json!({
                                        "Name": c["Names"][0].as_str().unwrap_or("").trim_start_matches('/'),
                                        "IPv4Address": format!("{ip}/{prefix}"),
                                    }),
                                );
                            }
                        }
                        n["Containers"] = Value::Object(on);
                        ok(stream, 200, &n)
                    }
                    None => fail(stream, 404, &format!("network {name} not found")),
                }
            }
            ("POST", ["networks", "create"]) => {
                let spec: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                let Some(name) = spec["Name"].as_str().filter(|n| is_name(n)) else {
                    return Some(fail(stream, 400, "a network name is required"));
                };
                // Asked for and not there is a refusal, not a bridge
                // that is quietly something else.
                // An overlay is taken: with one machine in the swarm,
                // the network that spans it is a bridge.
                if let Some(d) = spec["Driver"]
                    .as_str()
                    .filter(|d| !matches!(*d, "" | "bridge" | "overlay"))
                {
                    return Some(fail(
                        stream,
                        400,
                        &format!(
                            "rustainer does not implement the {d} network driver, only bridge"
                        ),
                    ));
                }
                let ipam = &spec["IPAM"]["Config"][0];
                let warning = match () {
                    () if spec["EnableIPv6"] == true => {
                        "rustainer does not implement IPv6 networks: this one is IPv4 only"
                    }
                    () if ipam["IPRange"].as_str().is_some_and(|r| !r.is_empty()) => {
                        "rustainer does not implement --ip-range: addresses come from the whole subnet"
                    }
                    // The gateway is the subnet's first address here.
                    () if ipam["Gateway"].as_str().is_some_and(|g| {
                        !g.is_empty()
                            && !ipam["Subnet"].as_str().is_some_and(|s| {
                                s.rsplit_once('.')
                                    .is_some_and(|(net, _)| g == format!("{net}.1"))
                            })
                    }) =>
                    {
                        "rustainer does not implement --gateway: the gateway is the subnet's first address"
                    }
                    () => "",
                };
                let mut args = vec!["network", "create", name];
                if spec["Internal"] == true {
                    args.push("--internal");
                }
                if let Some(subnet) = spec["IPAM"]["Config"][0]["Subnet"]
                    .as_str()
                    .filter(|s| is_name(s))
                {
                    args.extend(["--subnet", subnet]);
                }
                let (code, _, err) = self.capture(&args);
                let err = String::from_utf8_lossy(&err);
                match code {
                    0 => {
                        self.set_labels("network", name, &spec["Labels"]);
                        ok(stream, 201, &json!({ "Id": name, "Warning": warning }))
                    }
                    _ if err.contains("already exists") => fail(stream, 409, &err),
                    _ => fail(stream, 400, &err),
                }
            }
            ("POST", ["networks", net, verb @ ("connect" | "disconnect")]) => {
                let want: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                let asked = want["Container"].as_str().unwrap_or("");
                let Some(name) = self.resolve(asked) else {
                    return Some(fail(stream, 404, &format!("No such container: {asked}")));
                };
                if !self.docker_networks().iter().any(|n| n["Name"] == *net) {
                    return Some(fail(stream, 404, &format!("network {net} not found")));
                }
                if self.paths.dir(&name).exists() {
                    // Started once: the engine's own, which does it to
                    // a running container and records it for a stopped one.
                    let (code, _, err) = self.capture(&["network", verb, net, &name]);
                    return Some(match code {
                        0 => empty(stream, 200),
                        _ => fail(stream, 403, &String::from_utf8_lossy(&err)),
                    });
                }
                // Created and not started: it is a note, and so is this.
                let Some(mut note) = self.read_note(&name) else {
                    return Some(fail(stream, 404, &format!("No such container: {asked}")));
                };
                let mut extras: Vec<Value> = note["ExtraNetworks"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                extras.retain(|e| e["Name"] != *net);
                if *verb == "connect" {
                    extras
                        .push(json!({ "Name": net, "Aliases": want["EndpointConfig"]["Aliases"] }));
                }
                note["ExtraNetworks"] = Value::Array(extras);
                match std::fs::write(self.note_path(&name), note.to_string()) {
                    Ok(()) => empty(stream, 200),
                    Err(e) => Err(e),
                }
            }
            ("DELETE", ["networks", name]) => {
                let (code, _, err) = self.capture(&["network", "rm", name]);
                let err = String::from_utf8_lossy(&err);
                match code {
                    0 => {
                        self.set_labels("network", name, &Value::Null);
                        empty(stream, 204)
                    }
                    _ if err.contains("no network") => fail(stream, 404, &err),
                    // Still in use: Docker's 403 for the same refusal.
                    _ => fail(stream, 403, &err),
                }
            }
            ("GET", ["volumes"]) => {
                let mut f = filters(req);
                let mut volumes = self.docker_volumes();
                // Dangling: no container, running or not, mounts it.
                if let Some(want) = f.remove("dangling") {
                    let want = want.iter().any(|v| v == "true" || v == "1");
                    let used: Vec<Value> = self
                        .docker_ps(true)
                        .iter()
                        .flat_map(|c| c["Mounts"].as_array().cloned().unwrap_or_default())
                        .map(|m| m["Name"].clone())
                        .collect();
                    volumes.retain(|v| used.contains(&v["Name"]) != want);
                }
                let listed = keep(
                    volumes,
                    &f,
                    &[
                        BY_LABEL,
                        ("name", |n, v| {
                            name_matches(n["Name"].as_str().unwrap_or(""), v)
                        }),
                        ("driver", |n, v| n["Driver"] == *v),
                    ],
                );
                match listed {
                    Ok(l) => ok(stream, 200, &json!({ "Volumes": l, "Warnings": [] })),
                    Err(e) => fail(stream, 400, &e),
                }
            }
            ("GET", ["volumes", name]) => {
                match self
                    .docker_volumes()
                    .into_iter()
                    .find(|v| v["Name"] == *name)
                {
                    Some(v) => ok(stream, 200, &v),
                    None => fail(stream, 404, &format!("get {name}: no such volume")),
                }
            }
            ("POST", ["volumes", "create"]) => {
                let spec: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                // A volume here is a directory. One asked to be an NFS
                // export or a tmpfs would be neither, and its data
                // would land somewhere nobody chose.
                let driver = spec["Driver"].as_str().unwrap_or("");
                if !matches!(driver, "" | "local")
                    || spec["DriverOpts"]
                        .as_object()
                        .is_some_and(|o| !o.is_empty())
                {
                    return Some(fail(
                        stream,
                        400,
                        "rustainer does not implement volume drivers or driver options: \
                         a volume is a directory on this machine",
                    ));
                }
                let name = match spec["Name"].as_str().filter(|n| !n.is_empty()) {
                    Some(n) if !is_name(n) => {
                        return Some(fail(stream, 400, &format!("not a valid volume name: {n}")));
                    }
                    Some(n) => n.to_owned(),
                    // Unnamed: Docker makes a name up, and so does this.
                    None => {
                        let mut b = [0u8; 16];
                        let got = std::fs::File::open("/dev/urandom")
                            .and_then(|mut f| f.read_exact(&mut b));
                        if let Err(e) = got {
                            return Some(Err(e));
                        }
                        b.iter().map(|x| format!("{x:02x}")).collect()
                    }
                };
                // Creating one that exists hands back the one that exists.
                let find = |s: &Self| s.docker_volumes().into_iter().find(|v| v["Name"] == *name);
                if let Some(v) = find(self) {
                    return Some(ok(stream, 201, &v));
                }
                let (_, _, err) = self.capture(&["volume", "create", &name]);
                self.set_labels("volume", &name, &spec["Labels"]);
                match find(self) {
                    Some(v) => ok(stream, 201, &v),
                    None => fail(stream, 500, &String::from_utf8_lossy(&err)),
                }
            }
            ("DELETE", ["volumes", name]) => {
                let (code, _, err) = self.capture(&["volume", "rm", name]);
                let err = String::from_utf8_lossy(&err);
                match code {
                    0 => {
                        self.set_labels("volume", name, &Value::Null);
                        empty(stream, 204)
                    }
                    _ if err.contains("no such volume") => fail(stream, 404, &err),
                    _ => fail(stream, 409, &err),
                }
            }
            // `docker inspect NAME` asks for it as each kind of thing in
            // turn. There are no plugins, so none is called that - which
            // is "no such", and lets the client say so.
            ("GET", ["plugins", name, "json"]) => {
                fail(stream, 404, &format!("plugin {name} not found"))
            }
            (method, _) => fail(
                stream,
                501,
                &format!("{method} /{path} is not implemented by rustainer's Docker API"),
            ),
        })
    }

    /// Run the CLI and collect what it said.
    fn capture(&self, args: &[&str]) -> (i32, Vec<u8>, Vec<u8>) {
        self.capture_as(None, args)
    }

    /// `capture`, signed in to the registry as `auth` - in the command's
    /// environment, never on its command line.
    fn capture_as(&self, auth: Option<String>, args: &[&str]) -> (i32, Vec<u8>, Vec<u8>) {
        let mut cmd = std::process::Command::new(&self.exe);
        if let Some(root) = &self.root_arg {
            cmd.arg("--root").arg(root);
        }
        if let Some(auth) = auth {
            cmd.env("RUSTAINER_REGISTRY_AUTH", auth);
        }
        match cmd.args(args).stdin(std::process::Stdio::null()).output() {
            Ok(o) => (o.status.code().unwrap_or(-1), o.stdout, o.stderr),
            Err(e) => (-1, Vec::new(), e.to_string().into_bytes()),
        }
    }

    /// Where the notes are kept: created-but-not-started containers and
    /// exec instances, one JSON file each.
    fn note_path(&self, name: &str) -> PathBuf {
        let root = self.paths.containers();
        let root = root.parent().unwrap_or(&root).join("docker-api");
        let _ = std::fs::create_dir_all(&root);
        // A name becomes a file name, so it is only ever these.
        let safe: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || "_.-".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        root.join(format!("{safe}.json"))
    }

    /// Labels of a network or a volume. The engine has no notion of
    /// them, so they are kept beside the other notes, under a suffix no
    /// container note has.
    fn labels_path(&self, kind: &str, name: &str) -> PathBuf {
        self.note_path(&format!("{kind}-{name}"))
            .with_extension("labels")
    }

    fn set_labels(&self, kind: &str, name: &str, labels: &Value) {
        let path = self.labels_path(kind, name);
        if labels.as_object().is_some_and(|l| !l.is_empty()) {
            let _ = std::fs::write(path, labels.to_string());
        } else {
            let _ = std::fs::remove_file(path);
        }
    }

    fn labels(&self, kind: &str, name: &str) -> Value {
        std::fs::read(self.labels_path(kind, name))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_else(|| json!({}))
    }

    /// The container a client means by `token`: a name, an id, or the
    /// start of one id and no other.
    fn resolve(&self, token: &str) -> Option<String> {
        if self.paths.dir(token).exists() || self.note_path(token).exists() {
            return Some(token.to_owned());
        }
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let started = self.paths.list().unwrap_or_default();
        let created = self.created_only(&started);
        let mut found = started
            .iter()
            .map(|n| (n.clone(), docker_id(n, self.read_note(n).as_ref())))
            .chain(
                created
                    .iter()
                    .map(|(n, note)| (n.clone(), docker_id(n, Some(note)))),
            )
            .filter(|(_, id)| id.starts_with(token))
            .map(|(n, _)| n);
        let one = found.next()?;
        found.next().is_none().then_some(one)
    }

    fn read_note(&self, name: &str) -> Option<Value> {
        serde_json::from_slice(&std::fs::read(self.note_path(name)).ok()?).ok()
    }

    fn docker_version(&self) -> Value {
        let sys = self.system();
        json!({
            "Version": env!("CARGO_PKG_VERSION"),
            "ApiVersion": API_VERSION,
            "MinAPIVersion": "1.24",
            "Os": "linux",
            "Arch": arch(),
            "KernelVersion": sys["kernel"],
            "GitCommit": "",
            "GoVersion": "none: rustainer",
            "Components": [{ "Name": "rustainer", "Version": env!("CARGO_PKG_VERSION") }],
        })
    }

    fn docker_info(&self) -> Value {
        let sys = self.system();
        let all = self.docker_ps(true);
        let running = all.iter().filter(|c| c["State"] == "running").count();
        json!({
            "ID": "rustainer",
            "Name": sys["hostname"].as_str().unwrap_or("rustainer"),
            "ServerVersion": env!("CARGO_PKG_VERSION"),
            "Containers": all.len(),
            "ContainersRunning": running,
            "ContainersPaused": 0,
            "ContainersStopped": all.len() - running,
            "Images": self.docker_images().len(),
            "Driver": "overlayfs",
            "OperatingSystem": "rustainer",
            "OSType": "linux",
            "Architecture": arch(),
            "KernelVersion": sys["kernel"],
            "NCPU": std::thread::available_parallelism().map_or(1, |n| n.get()),
            // The first line of /proc/meminfo, which is in kilobytes.
            "MemTotal": std::fs::read_to_string("/proc/meminfo")
                .ok()
                .and_then(|m| m.lines().next()?.split_whitespace().nth(1)?.parse::<u64>().ok())
                .map_or(0, |kb| kb * 1024),
            "DockerRootDir": Store::default_root().display().to_string(),
            "Swarm": self.swarm_info(),
            "Warnings": ["This is rustainer answering the Docker API; not every call is implemented."],
        })
    }

    /// Every container, running or not, plus the ones only created.
    fn docker_ps(&self, all: bool) -> Vec<Value> {
        let mut out = Vec::new();
        let mut ids = self.paths.list().unwrap_or_default();
        ids.sort();
        for id in &ids {
            let Ok(st) = State::load(&self.paths, id) else {
                continue;
            };
            let observed = st.observed_status();
            let running = matches!(observed, Status::Running | Status::Created);
            let restarting = st.restarting();
            if !all && !running && !restarting {
                continue;
            }
            let cfg = Config::load(&self.paths, id).ok();
            let note = self.read_note(id);
            let paused = running
                && st
                    .init_pid
                    .is_some_and(|p| rustainer_core::cgroup::frozen(p, id));
            let health = self.health(id).filter(|_| running);
            let status = if paused {
                "Up (Paused)".to_owned()
            } else if let Some(h) = &health {
                match h.as_str() {
                    "starting" => "Up (health: starting)".to_owned(),
                    h => format!("Up ({h})"),
                }
            } else if running {
                "Up".to_owned()
            } else if restarting {
                let code = st.exit_code.or(st.signal.map(|s| 128 + s)).unwrap_or(-1);
                format!("Restarting ({code})")
            } else {
                // Killed by a signal is 128 plus the signal, as a shell
                // and Docker both report it.
                let code = st.exit_code.or(st.signal.map(|s| 128 + s)).unwrap_or(-1);
                format!("Exited ({code})")
            };
            out.push(json!({
                "Id": docker_id(id, note.as_ref()),
                "Names": [format!("/{id}")],
                "Image": note.as_ref().and_then(|n| n["Image"].as_str()).unwrap_or(""),
                "ImageID": "",
                "Command": st.command.join(" "),
                "Created": st.created_at,
                "State": match (paused, running) {
                    (true, _) => "paused",
                    (_, true) => "running",
                    _ if restarting => "restarting",
                    _ => "exited",
                },
                "Status": status,
                "Health": { "Status": health.as_deref().unwrap_or("none"), "FailingStreak": 0 },
                "Ports": cfg.as_ref().map(|c| c.ports.iter().map(|p| json!({
                    "IP": p.host_ip.to_string(), "PrivatePort": p.container_port,
                    "PublicPort": p.host_port, "Type": "tcp",
                })).collect::<Vec<_>>()).unwrap_or_default(),
                "Labels": labels_of(note.as_ref()),
                "Mounts": mounts_of(note.as_ref()),
                "NetworkSettings": { "Networks": networks_of(cfg.as_ref(), note.as_ref()) },
            }));
        }
        if all {
            for (id, note) in self.created_only(&ids) {
                out.push(json!({
                    "Id": docker_id(&id, Some(&note)),
                    "Names": [format!("/{id}")], "Image": note["Image"],
                    "ImageID": "", "Command": "", "Created": note["CreatedAt"],
                    "State": "created", "Status": "Created", "Ports": [],
                    "Health": { "Status": "none", "FailingStreak": 0 },
                    "Labels": labels_of(Some(&note)),
                    "Mounts": mounts_of(Some(&note)),
                    "NetworkSettings": { "Networks": networks_of(None, Some(&note)) },
                }));
            }
        }
        out
    }

    /// Notes for containers that were created and never started.
    fn created_only(&self, started: &[String]) -> Vec<(String, Value)> {
        let dir = self.note_path("x");
        let Some(dir) = dir.parent() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(id) = name
                .strip_suffix(".json")
                .filter(|n| !n.starts_with("exec-"))
            else {
                continue;
            };
            if !started.iter().any(|s| s == id)
                && let Some(note) = self.read_note(id)
            {
                out.push((id.to_owned(), note));
            }
        }
        out
    }

    fn docker_create(&self, stream: &mut TcpStream, req: &http::Request) -> std::io::Result<()> {
        let mut spec: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return fail(stream, 400, &format!("bad JSON: {e}")),
        };
        let Some(image) = spec["Image"]
            .as_str()
            .filter(|s| is_name(s))
            .map(str::to_owned)
        else {
            return fail(stream, 400, "an image is required");
        };
        // Docker's own answer for an image that is not here, which is
        // what makes `docker run` go and pull it.
        if Store::new(Store::default_root()).local(&image).is_none() {
            return fail(stream, 404, &format!("No such image: {image}"));
        }
        let id = match req.param("name").filter(|n| !n.is_empty()) {
            Some(n) if !is_name(&n) || n.contains(['/', ':', '@']) => {
                return fail(stream, 400, &format!("not a valid container name: {n}"));
            }
            Some(n) => n,
            None => {
                let mut b = [0u8; 6];
                std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
                b.iter().map(|x| format!("{x:02x}")).collect()
            }
        };
        if self.paths.dir(&id).exists() || self.note_path(&id).exists() {
            return fail(
                stream,
                409,
                &format!("Conflict. The container name \"/{id}\" is already in use"),
            );
        }
        // `--mount type=bind` names something that has to be there.
        // (`-v` is the one that makes a missing directory; this is the
        // one that was written to refuse.)
        for m in spec["HostConfig"]["Mounts"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if m["Type"] == "bind"
                && let Some(source) = m["Source"].as_str()
                && !std::path::Path::new(source).exists()
            {
                return fail(
                    stream,
                    400,
                    &format!(
                        "invalid mount config for type \"bind\": bind source path does not exist: {source}"
                    ),
                );
            }
        }
        // `container:` followed by an id, as Compose writes
        // `network_mode: service:web`: the engine knows names.
        for key in ["NetworkMode", "IpcMode"] {
            let Some(other) = spec["HostConfig"][key]
                .as_str()
                .and_then(|m| m.strip_prefix("container:"))
                .map(str::to_owned)
            else {
                continue;
            };
            match self.resolve(&other) {
                Some(name) => spec["HostConfig"][key] = json!(format!("container:{name}")),
                None => return fail(stream, 404, &format!("No such container: {other}")),
            }
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        spec["CreatedAt"] = json!(now);
        // `-v /data`, a destination and nothing else: a volume nobody
        // named, made for this container and removed with it when that
        // is asked for. Given a name here, it is a volume like any other.
        // (An image's own VOLUME lines are the engine's to see to: it
        // keeps their data beside the container.)
        let taken: Vec<String> = spec["HostConfig"]["Binds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b.as_str()?.split(':').nth(1).map(str::to_owned))
            .chain(
                spec["HostConfig"]["Mounts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|m| m["Target"].as_str().map(str::to_owned)),
            )
            .collect();
        let wanted: Vec<String> = spec["Volumes"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(path, _)| path.clone())
            .filter(|p| p.starts_with('/') && !p.contains(':') && !taken.contains(p))
            .collect();
        let mut anonymous = Vec::new();
        let unnamed = || -> std::io::Result<String> {
            let mut b = [0u8; 32];
            std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
            Ok(b.iter().map(|x| format!("{x:02x}")).collect())
        };
        // The same thing as Compose writes it: a volume mount that
        // names no volume.
        for m in spec["HostConfig"]["Mounts"]
            .as_array_mut()
            .into_iter()
            .flatten()
        {
            if m["Type"] == "volume" && m["Source"].as_str().is_none_or(str::is_empty) {
                let name = unnamed()?;
                m["Source"] = json!(name);
                anonymous.push(name);
            }
        }
        for path in wanted {
            let name = unnamed()?;
            let bind = json!(format!("{name}:{path}"));
            match spec["HostConfig"]["Binds"].as_array_mut() {
                Some(binds) => binds.push(bind),
                None => spec["HostConfig"]["Binds"] = json!([bind]),
            }
            anonymous.push(name);
        }
        spec["AnonymousVolumes"] = json!(anonymous);
        let mut b = [0u8; 32];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
        let long: String = b.iter().map(|x| format!("{x:02x}")).collect();
        spec["Id"] = json!(long);
        std::fs::write(self.note_path(&id), spec.to_string())?;
        ok(
            stream,
            201,
            &json!({ "Id": long, "Warnings": Self::unsupported(&spec) }),
        )
    }

    /// What a container was asked to have that this engine cannot give
    /// it: said back as warnings, which the client prints. Ignoring a
    /// setting in silence leaves a person believing it took effect.
    fn unsupported(spec: &Value) -> Vec<String> {
        let host = &spec["HostConfig"];
        let set = |v: &Value| match v {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => !o.is_empty(),
        };
        let mut out = Vec::new();
        for (key, flag, instead) in [
            (
                "Dns",
                "--dns",
                "the container uses this machine's resolvers",
            ),
            (
                "DnsSearch",
                "--dns-search",
                "the container uses this machine's search domains",
            ),
            (
                "DnsOptions",
                "--dns-option",
                "the container uses this machine's resolver options",
            ),
            (
                "GroupAdd",
                "--group-add",
                "the user has only its own groups",
            ),
            (
                "CpusetCpus",
                "--cpuset-cpus",
                "the container may run on any CPU",
            ),
            (
                "CpusetMems",
                "--cpuset-mems",
                "the container may use any memory node",
            ),
            (
                "CpuShares",
                "--cpu-shares",
                "the container has the default CPU weight",
            ),
            (
                "MemoryReservation",
                "--memory-reservation",
                "no soft limit is set",
            ),
            (
                "OomKillDisable",
                "--oom-kill-disable",
                "the container can be killed for memory",
            ),
            ("Links", "--link", "use a network both containers are on"),
            ("VolumesFrom", "--volumes-from", "name the volumes with -v"),
            (
                "CgroupParent",
                "--cgroup-parent",
                "the engine chooses the cgroup",
            ),
            (
                "UsernsMode",
                "--userns",
                "the engine chooses the user namespace",
            ),
            (
                "StorageOpt",
                "--storage-opt",
                "the writable layer has no size limit",
            ),
        ] {
            if set(&host[key]) {
                out.push(format!("rustainer does not implement {flag}: {instead}"));
            }
        }
        if host["LogConfig"]["Type"]
            .as_str()
            .is_some_and(|t| !matches!(t, "" | "json-file" | "local"))
        {
            out.push(format!(
                "rustainer has one log driver, its own files: --log-driver {} is not used",
                host["LogConfig"]["Type"].as_str().unwrap_or("")
            ));
        }
        for (name, _) in host["LogConfig"]["Config"]
            .as_object()
            .into_iter()
            .flatten()
        {
            if !matches!(name.as_str(), "max-size" | "max-file") {
                out.push(format!("rustainer does not implement --log-opt {name}"));
            }
        }
        for (key, flag) in [("PidMode", "--pid"), ("UTSMode", "--uts")] {
            if host[key]
                .as_str()
                .is_some_and(|m| !matches!(m, "" | "host" | "private"))
            {
                out.push(format!(
                    "rustainer does not implement {flag} {}: the container has its own",
                    host[key].as_str().unwrap_or("")
                ));
            }
        }
        if host["UTSMode"] == "host" {
            out.push(
                "rustainer does not implement --uts host: the container has its own hostname"
                    .into(),
            );
        }
        for o in host["SecurityOpt"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if !o.starts_with("seccomp=") && !o.starts_with("no-new-privileges") {
                out.push(format!("rustainer does not implement --security-opt {o}"));
            }
        }
        if set(&spec["MacAddress"]) {
            out.push("rustainer does not implement --mac-address: the engine chooses one".into());
        }
        if host["PublishAllPorts"] == true {
            out.push("rustainer does not implement -P: name each port to publish with -p".into());
        }
        for port in host["PortBindings"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(p, _)| p)
        {
            if port.contains('/') && !port.ends_with("/tcp") {
                out.push(format!(
                    "rustainer does not implement -p {port}: only TCP ports are published"
                ));
            }
        }
        out
    }

    /// The note, as the arguments of the `run` it describes.
    fn run_args(id: &str, spec: &Value) -> Vec<String> {
        let mut a: Vec<String> = vec!["run".into(), "-d".into(), "--name".into(), id.into()];
        let host = &spec["HostConfig"];
        let strs = |v: &Value| -> Vec<String> {
            v.as_array()
                .map(|l| {
                    l.iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut flag = |name: &str, value: String| {
            a.push(name.into());
            a.push(value);
        };
        match host["NetworkMode"].as_str().unwrap_or("") {
            "" | "default" | "bridge" => {}
            other => flag("--network", other.to_owned()),
        }
        for (port, binds) in host["PortBindings"].as_object().into_iter().flatten() {
            let Some(container) = port
                .strip_suffix("/tcp")
                .or(Some(port))
                .filter(|p| !p.contains('/'))
            else {
                continue;
            };
            for b in binds.as_array().into_iter().flatten() {
                let host_port = b["HostPort"]
                    .as_str()
                    .filter(|p| !p.is_empty())
                    .unwrap_or(container);
                match b["HostIp"].as_str().filter(|i| !i.is_empty()) {
                    Some(ip) => flag("-p", format!("{ip}:{host_port}:{container}")),
                    None => flag("-p", format!("{host_port}:{container}")),
                }
            }
        }
        // The names its network is to know it by: a Compose service is
        // reached as `db`, not as `project-db-1`.
        let mut aliases: Vec<&str> = Vec::new();
        for end in spec["NetworkingConfig"]["EndpointsConfig"]
            .as_object()
            .into_iter()
            .flat_map(|o| o.values())
        {
            for a in end["Aliases"].as_array().into_iter().flatten() {
                if let Some(a) = a.as_str().filter(|a| *a != id && is_name(a))
                    && !aliases.contains(&a)
                {
                    aliases.push(a);
                }
            }
        }
        // Networks besides the first: the ones it was connected to
        // after it was created, and - from a client that names them
        // all at once - every one in the create that is not the first.
        let first = host["NetworkMode"].as_str().unwrap_or("");
        let mut extras: Vec<&str> = Vec::new();
        for e in spec["ExtraNetworks"].as_array().into_iter().flatten() {
            if let Some(name) = e["Name"].as_str().filter(|n| is_name(n)) {
                extras.push(name);
            }
            for a in e["Aliases"].as_array().into_iter().flatten() {
                if let Some(a) = a.as_str().filter(|a| *a != id && is_name(a))
                    && !aliases.contains(&a)
                {
                    aliases.push(a);
                }
            }
        }
        if !matches!(first, "" | "default" | "bridge" | "host" | "none") {
            for name in spec["NetworkingConfig"]["EndpointsConfig"]
                .as_object()
                .into_iter()
                .flat_map(|o| o.keys())
            {
                if name != first && is_name(name) && !extras.contains(&name.as_str()) {
                    extras.push(name);
                }
            }
        }
        for a in aliases {
            flag("--network-alias", a.to_owned());
        }
        for name in extras {
            flag("--extra-network", name.to_owned());
        }
        for b in strs(&host["Binds"]) {
            flag("-v", b);
        }
        for m in host["Mounts"].as_array().into_iter().flatten() {
            // A tmpfs has no source; it is made further down.
            if m["Type"] == "tmpfs" {
                continue;
            }
            if let (Some(src), Some(dst)) = (m["Source"].as_str(), m["Target"].as_str()) {
                let ro = if m["ReadOnly"] == true { ":ro" } else { "" };
                flag("-v", format!("{src}:{dst}{ro}"));
            }
        }
        for e in strs(&spec["Env"]) {
            flag("-e", e);
        }
        for (key, name) in [
            ("WorkingDir", "--workdir"),
            ("User", "--user"),
            ("Hostname", "--hostname"),
        ] {
            if let Some(v) = spec[key].as_str().filter(|v| !v.is_empty()) {
                flag(name, v.to_owned());
            }
        }
        if let Some(m) = host["Memory"].as_u64().filter(|m| *m > 0) {
            flag("--memory", m.to_string());
        }
        if let Some(n) = host["NanoCpus"].as_u64().filter(|n| *n > 0) {
            flag("--cpus", (n as f64 / 1e9).to_string());
        }
        if let Some(p) = host["PidsLimit"].as_i64().filter(|p| *p > 0) {
            flag("--pids-limit", p.to_string());
        }
        match host["RestartPolicy"]["Name"].as_str().unwrap_or("") {
            "" | "no" => {}
            "on-failure" => match host["RestartPolicy"]["MaximumRetryCount"].as_u64() {
                Some(n) if n > 0 => flag("--restart", format!("on-failure:{n}")),
                _ => flag("--restart", "on-failure".into()),
            },
            other => flag("--restart", other.to_owned()),
        }
        for c in strs(&host["CapAdd"]) {
            flag("--cap-add", c);
        }
        for c in strs(&host["CapDrop"]) {
            flag("--cap-drop", c);
        }
        // The rest of what `docker run` can ask for that this engine
        // has a flag of its own for. What it has none for is not
        // dropped in silence: see `unsupported`.
        for h in strs(&host["ExtraHosts"]) {
            flag("--add-host", h);
        }
        for (path, options) in host["Tmpfs"].as_object().into_iter().flatten() {
            match options.as_str().filter(|o| !o.is_empty()) {
                Some(o) => flag("--tmpfs", format!("{path}:{o}")),
                None => flag("--tmpfs", path.clone()),
            }
        }
        for m in host["Mounts"].as_array().into_iter().flatten() {
            if let (Some("tmpfs"), Some(target)) = (m["Type"].as_str(), m["Target"].as_str()) {
                match m["TmpfsOptions"]["SizeBytes"].as_u64().filter(|n| *n > 0) {
                    Some(size) => flag("--tmpfs", format!("{target}:size={size}")),
                    None => flag("--tmpfs", target.to_owned()),
                }
            }
        }
        for u in host["Ulimits"].as_array().into_iter().flatten() {
            if let (Some(name), Some(soft), Some(hard)) =
                (u["Name"].as_str(), u["Soft"].as_i64(), u["Hard"].as_i64())
            {
                flag("--ulimit", format!("{name}={soft}:{hard}"));
            }
        }
        for (k, v) in host["Sysctls"].as_object().into_iter().flatten() {
            if let Some(v) = v.as_str() {
                flag("--sysctl", format!("{k}={v}"));
            }
        }
        if let Some(n) = host["ShmSize"].as_u64().filter(|n| *n > 0) {
            flag("--shm-size", n.to_string());
        }
        if let Some(n) = host["OomScoreAdj"].as_i64().filter(|n| *n != 0) {
            flag("--oom-score-adj", n.to_string());
        }
        for name in ["max-size", "max-file"] {
            if let Some(v) = host["LogConfig"]["Config"][name]
                .as_str()
                .filter(|v| !v.is_empty())
            {
                flag("--log-opt", format!("{name}={v}"));
            }
        }
        if host["PidMode"] == "host" {
            flag("--pid", "host".into());
        }
        if let Some(ipc) = host["IpcMode"]
            .as_str()
            .filter(|m| *m == "host" || m.starts_with("container:"))
        {
            flag("--ipc", ipc.to_owned());
        }
        for o in strs(&host["SecurityOpt"]) {
            if o.starts_with("seccomp=") {
                flag("--security-opt", o);
            }
        }
        for d in host["Devices"].as_array().into_iter().flatten() {
            if let Some(on_host) = d["PathOnHost"].as_str() {
                match d["PathInContainer"]
                    .as_str()
                    .filter(|p| !p.is_empty() && *p != on_host)
                {
                    Some(inside) => flag("--device", format!("{on_host}:{inside}")),
                    None => flag("--device", on_host.to_owned()),
                }
            }
        }
        if host["DeviceRequests"].as_array().is_some_and(|r| {
            r.iter()
                .any(|d| d["Capabilities"].to_string().contains("gpu"))
        }) {
            flag("--gpus", "all".into());
        }
        if let Some(sig) = spec["StopSignal"].as_str().filter(|s| !s.is_empty()) {
            flag("--stop-signal", sig.to_owned());
        }
        // A health check: `NONE`, a shell command, or an argv - which
        // is said to a shell here, each word quoted.
        let test = strs(&spec["Healthcheck"]["Test"]);
        let mut no_healthcheck = false;
        match test.split_first() {
            Some((kind, _)) if kind == "NONE" => no_healthcheck = true,
            Some((kind, rest)) if kind == "CMD-SHELL" && !rest.is_empty() => {
                flag("--health-cmd", rest.join(" "));
            }
            Some((kind, rest)) if kind == "CMD" && !rest.is_empty() => {
                let quoted: Vec<String> = rest
                    .iter()
                    .map(|w| format!("'{}'", w.replace('\'', "'\\''")))
                    .collect();
                flag("--health-cmd", quoted.join(" "));
            }
            _ => {}
        }
        if !test.is_empty() && test[0] != "NONE" {
            // Docker's are nanoseconds; this engine counts in seconds.
            if let Some(ns) = spec["Healthcheck"]["Interval"].as_u64().filter(|n| *n > 0) {
                flag("--health-interval", (ns / 1_000_000_000).max(1).to_string());
            }
            if let Some(n) = spec["Healthcheck"]["Retries"].as_u64().filter(|n| *n > 0) {
                flag("--health-retries", n.to_string());
            }
        }
        for end in spec["NetworkingConfig"]["EndpointsConfig"]
            .as_object()
            .into_iter()
            .flat_map(|o| o.values())
        {
            if let Some(ip) = end["IPAMConfig"]["IPv4Address"]
                .as_str()
                .filter(|i| !i.is_empty())
            {
                flag("--ip", ip.to_owned());
            }
        }
        let mut command = strs(&spec["Cmd"]);
        let entry = strs(&spec["Entrypoint"]);
        if let Some((first, rest)) = entry.split_first() {
            flag("--entrypoint", first.clone());
            command.splice(0..0, rest.iter().cloned());
        }
        if host["Privileged"] == true {
            a.push("--privileged".into());
        }
        if host["Init"] == true {
            a.push("--init".into());
        }
        if no_healthcheck {
            a.push("--no-healthcheck".into());
        }
        if host["ReadonlyRootfs"] == true {
            a.push("--read-only".into());
        }
        a.push(spec["Image"].as_str().unwrap_or("").to_owned());
        a.extend(command);
        a
    }

    fn docker_start(&self, stream: &mut TcpStream, id: &str) -> std::io::Result<()> {
        if let Ok(st) = State::load(&self.paths, id) {
            if matches!(st.observed_status(), Status::Running | Status::Created) {
                return empty(stream, 304);
            }
            // Stopped, and started again: this engine's `start`.
            let (code, _, err) = self.capture(&["start", id]);
            return match code {
                0 => empty(stream, 204),
                _ => fail(stream, 500, &String::from_utf8_lossy(&err)),
            };
        }
        let Some(spec) = self.read_note(id) else {
            return fail(stream, 404, &format!("No such container: {id}"));
        };
        let mut args = Self::run_args(id, &spec);
        if let Some([stdin, out, err]) = locked(&WAITING).remove(id) {
            // Someone is attached and holding the other ends: run it in
            // the foreground on those, and let them see it through.
            args[1] = if spec["Tty"] == true { "-it" } else { "-i" }.into();
            let mut cmd = std::process::Command::new(&self.exe);
            if let Some(root) = &self.root_arg {
                cmd.arg("--root").arg(root);
            }
            let mut child = cmd
                .args(&args)
                .stdin(stdin)
                .stdout(out)
                .stderr(err)
                .spawn()?;
            drop(cmd);
            let (dir, note) = (self.paths.dir(id), self.note_path(id));
            let mut spec = spec;
            std::thread::spawn(move || {
                let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(125);
                // It never became a container: whoever waits is told so.
                if !dir.exists() {
                    spec["Failed"] = json!(code.max(1));
                    let _ = std::fs::write(note, spec.to_string());
                }
            });
            return empty(stream, 204);
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, _, err) = self.capture(&args);
        if code == 0 {
            return empty(stream, 204);
        }
        // It never became a container. Whoever is waiting on it has to
        // be told, or waits for ever: one made to be removed when it
        // ends is removed now, and any other is marked as having failed.
        let mut spec = spec;
        if spec["HostConfig"]["AutoRemove"] == true {
            let _ = std::fs::remove_file(self.note_path(id));
            self.drop_anonymous(Some(&spec));
        } else {
            spec["Failed"] = json!(code.max(1));
            let _ = std::fs::write(self.note_path(id), spec.to_string());
        }
        let why = String::from_utf8_lossy(&err).trim().to_owned();
        // Said the way a client looks for it: `docker run` exits 127
        // for a command that is not there, and tells it by these words.
        let missing = [
            "was not found in",
            "is not in the container's PATH",
            "No such file",
        ];
        match missing.iter().any(|m| why.contains(m)) {
            true => fail(
                stream,
                400,
                &format!("executable file not found in $PATH: {why}"),
            ),
            false => fail(stream, 500, &why),
        }
    }

    fn docker_simple(
        &self,
        stream: &mut TcpStream,
        id: &str,
        args: &[&str],
    ) -> std::io::Result<()> {
        if !self.paths.dir(id).exists() {
            return fail(stream, 404, &format!("No such container: {id}"));
        }
        let (code, _, err) = self.capture(args);
        match code {
            0 => empty(stream, 204),
            _ => fail(stream, 500, &String::from_utf8_lossy(&err)),
        }
    }

    fn docker_rm(
        &self,
        stream: &mut TcpStream,
        req: &http::Request,
        id: &str,
    ) -> std::io::Result<()> {
        let existed = self.paths.dir(id).exists();
        if !existed && !self.note_path(id).exists() {
            return fail(stream, 404, &format!("No such container: {id}"));
        }
        let note = self.read_note(id).filter(|_| truthy(req.param("v")));
        if existed {
            let mut args = vec!["rm"];
            if truthy(req.param("force")) {
                args.push("--force");
            }
            args.push(id);
            let (code, _, err) = self.capture(&args);
            if code != 0 {
                return fail(stream, 409, &String::from_utf8_lossy(&err));
            }
        }
        let _ = std::fs::remove_file(self.note_path(id));
        self.drop_anonymous(note.as_ref());
        empty(stream, 204)
    }

    /// Remove the volumes that were made for one container and never
    /// named. One another container has since been given is refused by
    /// the engine, and stays.
    fn drop_anonymous(&self, note: Option<&Value>) {
        let names = note.and_then(|n| n["AnonymousVolumes"].as_array());
        for name in names.into_iter().flatten().filter_map(Value::as_str) {
            let _ = self.capture(&["volume", "rm", name]);
        }
    }

    /// Say, when the container has exited, with what.
    ///
    /// In two parts, as Docker's does: the headers at once, the answer
    /// when there is one. A client that is about to start a container
    /// asks this first and does not go on until the headers arrive, so
    /// holding the whole response back until the exit means the
    /// container it is waiting on never starts.
    fn docker_wait(
        &self,
        stream: &mut TcpStream,
        id: &str,
        until_removed: bool,
    ) -> std::io::Result<()> {
        if !self.paths.dir(id).exists() && !self.note_path(id).exists() {
            return fail(stream, 404, &format!("No such container: {id}"));
        }
        stream.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nApi-Version: {API_VERSION}\r\nContent-Type: application/json\r\n\
                 Connection: close\r\n\r\n"
            )
            .as_bytes(),
        )?;
        stream.flush()?;
        let mut seen = false;
        let answer = loop {
            match State::load(&self.paths, id) {
                Ok(st) if st.observed_status() == Status::Exited => {
                    let code = st.exit_code.or(st.signal.map(|s| 128 + s)).unwrap_or(-1);
                    if self
                        .read_note(id)
                        .is_some_and(|n| n["HostConfig"]["AutoRemove"] == true)
                    {
                        // Not while its output is still being read: a
                        // reader sees the exit and finishes on its own,
                        // so this is short. Bounded all the same.
                        for _ in 0..250 {
                            if !locked(&FOLLOWING).contains_key(id) {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        let note = self.read_note(id);
                        let _ = self.capture(&["rm", "--force", id]);
                        let _ = std::fs::remove_file(self.note_path(id));
                        self.drop_anonymous(note.as_ref());
                    }
                    break json!({ "StatusCode": code });
                }
                Ok(_) => seen = true,
                // Removed while being waited on, or never started and
                // then deleted: there is no status to report.
                Err(_) if self.read_note(id).is_some_and(|n| n["Failed"].is_number()) => {
                    let code = self
                        .read_note(id)
                        .map_or(json!(125), |n| n["Failed"].clone());
                    if let Some(mut n) = self.read_note(id) {
                        if n["HostConfig"]["AutoRemove"] == true {
                            let _ = std::fs::remove_file(self.note_path(id));
                        } else if let Some(o) = n.as_object_mut() {
                            o.remove("Failed");
                            let _ = std::fs::write(self.note_path(id), n.to_string());
                        }
                    }
                    break json!({ "StatusCode": code });
                }
                // Gone, which is what was being waited for.
                Err(_) if until_removed && !self.note_path(id).exists() => {
                    break json!({ "StatusCode": 0 });
                }
                Err(_) if seen || !self.note_path(id).exists() => {
                    break json!({ "StatusCode": 0,
                                  "Error": { "Message": format!("No such container: {id}") } });
                }
                Err(_) => {}
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        stream.write_all(answer.to_string().as_bytes())?;
        stream.flush()
    }

    /// `attach`. To a container that is running, or was created without
    /// a terminal or an open stdin, it is its output files followed. To
    /// one created with either and not started yet - which is what
    /// `docker run -it` and `docker run -i` do - it is the making of the
    /// streams that `start` will then run the container on.
    fn docker_attach(
        &self,
        stream: &mut TcpStream,
        req: &http::Request,
        id: &str,
    ) -> std::io::Result<()> {
        let note = self.read_note(id).unwrap_or(Value::Null);
        let tty = note["Tty"] == true;
        let stdin = truthy(req.param("stdin")) && note["OpenStdin"] == true;
        if self.paths.dir(id).exists() || !(tty || stdin) {
            // What it prints from now on. What it printed before - a
            // container started again has a log already - is `logs`,
            // or an attach that asks for it.
            return self.docker_follow(stream, req, id, true, truthy(req.param("logs")));
        }
        let w = wires(tty)?;
        if tty {
            locked(&TERMINALS).insert(id.to_owned(), w.out.try_clone()?);
        }
        locked(&WAITING).insert(id.to_owned(), w.child);
        hijack(stream, req, tty)?;
        // ponytail: a client that attaches and never starts leaves this
        // thread waiting on streams nobody will open. Give the wait a
        // deadline if a tool turns out to do that.
        relay(stream, w.input, w.out, w.err, stdin);
        locked(&TERMINALS).remove(id);
        stream.shutdown(std::net::Shutdown::Both)
    }

    /// `logs`, `logs --follow` and `attach`: the container's two output
    /// files, as Docker's framed stream.
    fn docker_follow(
        &self,
        stream: &mut TcpStream,
        req: &http::Request,
        id: &str,
        follow: bool,
        replay: bool,
    ) -> std::io::Result<()> {
        if !self.paths.dir(id).exists() && !self.note_path(id).exists() {
            return fail(stream, 404, &format!("No such container: {id}"));
        }
        let _reading = Following::start(id);
        let head = if req.header("upgrade").is_some() {
            "HTTP/1.1 101 UPGRADED\r\nContent-Type: application/vnd.docker.multiplexed-stream\r\n\
             Connection: Upgrade\r\nUpgrade: tcp\r\n\r\n"
        } else {
            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.docker.multiplexed-stream\r\n\
             Connection: close\r\n\r\n"
        };
        stream.write_all(head.as_bytes())?;
        stream.flush()?;
        // Only what was asked for. A client that asked for one of the
        // two has nowhere to put the other, and one of them falls over
        // when handed it. Neither named means both.
        let asked = |name: &str| truthy(req.param(name));
        let both = !asked("stdout") && !asked("stderr");
        let files: Vec<(u8, PathBuf)> = [
            (1u8, "stdout", self.paths.stdout_log(id)),
            (2u8, "stderr", self.paths.stderr_log(id)),
        ]
        .into_iter()
        .filter(|(_, name, _)| both || asked(name))
        .map(|(kind, _, path)| (kind, path))
        .collect();
        let mut at = [0u64; 2];
        if !replay {
            for (i, (_, path)) in files.iter().enumerate() {
                at[i] = std::fs::metadata(path).map_or(0, |m| m.len());
            }
        }
        // Attached to one that has already exited: `start -a` attaches
        // and then starts, so the exit on record is the last run's and
        // not the end of this one. Waited for a while, not for ever -
        // nothing says a start is coming.
        let before = State::load(&self.paths, id)
            .ok()
            .filter(|st| !replay && st.observed_status() == Status::Exited)
            // Which run: the second it started in, and as what process.
            .map(|st| (st.started_at, st.init_pid));
        let began = std::time::Instant::now();
        let last_run = |st: &State| {
            before == Some((st.started_at, st.init_pid))
                && began.elapsed() < Duration::from_secs(30)
        };
        // `--tail N`: start each stream N lines from its end.
        // ponytail: per stream, so `--tail 5` can show five lines of
        // each. The two logs carry no shared clock to interleave by.
        if let Some(n) = req.param("tail").and_then(|t| t.parse::<usize>().ok()) {
            for (i, (_, path)) in files.iter().enumerate() {
                let bytes = std::fs::read(path).unwrap_or_default();
                at[i] = tail_start(&bytes, n) as u64;
            }
        }
        // `--since` and `--until`: where in each log those moments
        // fall, by the record of when its bytes arrived.
        let (since, until) = (micros(req.param("since")), micros(req.param("until")));
        let mut end = [u64::MAX; 2];
        for (i, (_, path)) in files.iter().enumerate() {
            if since.is_none() && until.is_none() {
                break;
            }
            let times = log_times(path);
            let len = std::fs::metadata(path).map_or(0, |m| m.len());
            if let Some(s) = since {
                let from = times.iter().find(|(_, t)| *t >= s).map_or(len, |(o, _)| *o);
                at[i] = at[i].max(from);
            }
            if let Some(u) = until {
                end[i] = times.iter().find(|(_, t)| *t > u).map_or(len, |(o, _)| *o);
            }
        }
        // `-t`: a line at a time, each with its time in front. What has
        // been read of a line not yet finished waits here.
        let stamps = truthy(req.param("timestamps"));
        // The whole log is also the files put aside for their size,
        // oldest first. Asked for a part of it - the end, or a span of
        // time - only the file being written is looked in.
        if replay
            && since.is_none()
            && until.is_none()
            && req.param("tail").is_none_or(|t| t == "all")
        {
            for (kind, path) in &files {
                let mut aside: Vec<(u32, PathBuf)> = (1..=99)
                    .map(|n| {
                        let mut name = path.as_os_str().to_owned();
                        name.push(format!(".{n}"));
                        (n, PathBuf::from(name))
                    })
                    .take_while(|(_, p)| p.exists())
                    .collect();
                aside.reverse();
                for (_, part) in aside {
                    let bytes = std::fs::read(&part).unwrap_or_default();
                    if !stamps {
                        for chunk in bytes.chunks(32 * 1024) {
                            frame(stream, *kind, chunk)?;
                        }
                        continue;
                    }
                    let times = log_times(&part);
                    let mut start = 0u64;
                    for line in bytes.split_inclusive(|b| *b == b'\n') {
                        frame(stream, *kind, &stamped(&times, start, line))?;
                        start += line.len() as u64;
                    }
                }
            }
        }
        let mut held: [Vec<u8>; 2] = [Vec::new(), Vec::new()];
        // Up to a moment is not a thing to wait past.
        let follow = follow && until.is_none();
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            // Read the state BEFORE the files: an exit seen first and
            // output read second cannot miss the last lines.
            let done = !follow
                || match State::load(&self.paths, id) {
                    Ok(st) => st.observed_status() == Status::Exited && !last_run(&st),
                    // Not started yet (attach comes before start), or
                    // already removed.
                    Err(_) => !self.note_path(id).exists(),
                };
            let mut moved = false;
            for (i, (kind, path)) in files.iter().enumerate() {
                let Ok(mut f) = std::fs::File::open(path) else {
                    continue;
                };
                // Shorter than what has been read of it: it was put
                // aside for reaching its size, and this is a new one.
                // ponytail: what was written between the last read and
                // that moment is in `<log>.1` and is not sent.
                if f.metadata()?.len() < at[i] {
                    at[i] = 0;
                    held[i].clear();
                }
                f.seek(SeekFrom::Start(at[i]))?;
                let times = if stamps { log_times(path) } else { Vec::new() };
                loop {
                    let room = end[i].saturating_sub(at[i]).min(buf.len() as u64) as usize;
                    let n = f.read(&mut buf[..room])?;
                    if n == 0 {
                        break;
                    }
                    if stamps {
                        held[i].extend_from_slice(&buf[..n]);
                        let mut start = at[i] + n as u64 - held[i].len() as u64;
                        while let Some(nl) = held[i].iter().position(|b| *b == b'\n') {
                            let line: Vec<u8> = held[i].drain(..=nl).collect();
                            frame(stream, *kind, &stamped(&times, start, &line))?;
                            start += line.len() as u64;
                        }
                    } else {
                        frame(stream, *kind, &buf[..n])?;
                    }
                    at[i] += n as u64;
                    moved = true;
                }
            }
            stream.flush()?;
            if done && !moved {
                // A last line that never got its newline.
                for (i, (kind, path)) in files.iter().enumerate() {
                    if !held[i].is_empty() {
                        let start = at[i] - held[i].len() as u64;
                        frame(stream, *kind, &stamped(&log_times(path), start, &held[i]))?;
                    }
                }
                return stream.flush();
            }
            if !moved {
                std::thread::sleep(Duration::from_millis(40));
            }
        }
    }

    fn docker_inspect(&self, id: &str) -> Option<Value> {
        let note = self.read_note(id);
        let st = State::load(&self.paths, id).ok();
        if st.is_none() && note.is_none() {
            return None;
        }
        let cfg = Config::load(&self.paths, id).ok();
        let observed = st.as_ref().map(State::observed_status);
        let running = matches!(observed, Some(Status::Running | Status::Created));
        let paused = running
            && st
                .as_ref()
                .and_then(|s| s.init_pid)
                .is_some_and(|p| rustainer_core::cgroup::frozen(p, id));
        // Between two runs under a restart policy: its supervisor is
        // waiting to start it again.
        let restarting = st.as_ref().is_some_and(State::restarting);
        let status = match observed {
            None => "created",
            Some(_) if paused => "paused",
            Some(_) if running => "running",
            Some(_) if restarting => "restarting",
            Some(_) => "exited",
        };
        // Published ports, as `docker port` reads them.
        let mut ports = serde_json::Map::new();
        for p in cfg.iter().flat_map(|c| &c.ports) {
            let binds = ports
                .entry(format!("{}/tcp", p.container_port))
                .or_insert_with(|| json!([]));
            if let Some(list) = binds.as_array_mut() {
                list.push(json!({
                    "HostIp": p.host_ip.to_string(),
                    "HostPort": p.host_port.to_string(),
                }));
            }
        }
        let health = self.health(id);
        // What was asked for, where a note has it; a check that came
        // with the image is known here only by its verdicts.
        let healthcheck = note
            .as_ref()
            .map(|n| n["Healthcheck"].clone())
            .filter(|h| h["Test"].is_array())
            .or_else(|| {
                health
                    .as_ref()
                    .map(|_| json!({ "Test": ["CMD-SHELL", ""] }))
            });
        let command = st.as_ref().map(|s| s.command.clone()).unwrap_or_default();
        let ip = cfg.as_ref().and_then(|c| c.ip.clone()).unwrap_or_default();
        let created = st
            .as_ref()
            .map(|s| s.created_at)
            .or_else(|| note.as_ref().and_then(|n| n["CreatedAt"].as_u64()))
            .unwrap_or(0);
        let image = note
            .as_ref()
            .and_then(|n| n["Image"].as_str())
            .unwrap_or("");
        // What it runs with: the image's own variables, and over them
        // the ones it was given.
        let given: Vec<String> = note
            .as_ref()
            .and_then(|n| n["Env"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|e| e.as_str().map(str::to_owned))
            .collect();
        let name_of = |e: &str| e.split('=').next().unwrap_or("").to_owned();
        let mut env: Vec<String> = Some(image)
            .filter(|i| !i.is_empty())
            .and_then(|i| Store::new(Store::default_root()).local(i))
            .map(|i| i.env)
            .unwrap_or_default()
            .into_iter()
            .filter(|e| !given.iter().any(|g| name_of(g) == name_of(e)))
            .collect();
        env.extend(given);
        let mut out = json!({
            "Id": docker_id(id, note.as_ref()),
            "Name": format!("/{id}"),
            "Created": rfc3339(created),
            "Path": command.first().cloned().unwrap_or_default(),
            "Args": command.iter().skip(1).collect::<Vec<_>>(),
            "Image": image,
            "State": {
                "Status": status,
                "Running": running,
                "Paused": paused,
                "Restarting": restarting,
                "OOMKilled": st.as_ref().is_some_and(|s| s.oom_killed),
                "Dead": false,
                "Pid": st.as_ref().and_then(|s| s.init_pid).filter(|_| running).unwrap_or(0),
                "ExitCode": st
                    .as_ref()
                    .and_then(|s| s.exit_code.or(s.signal.map(|x| 128 + x)))
                    .unwrap_or(0),
                "StartedAt": rfc3339(st.as_ref().and_then(|s| s.started_at).unwrap_or(0)),
                "FinishedAt": rfc3339(st.as_ref().and_then(|s| s.exited_at).unwrap_or(0)),
            },
            "Config": {
                "Image": image,
                "Cmd": command,
                "Env": env,
                "Hostname": st.as_ref().and_then(|s| s.hostname.clone()).unwrap_or_default(),
                // Whether it has a terminal and takes input: `docker start
                // -ai` asks before it decides what to attach.
                "Tty": note.as_ref().is_some_and(|n| n["Tty"] == true),
                "OpenStdin": note.as_ref().is_some_and(|n| n["OpenStdin"] == true),
                "StopTimeout": note.as_ref().map_or(Value::Null, |n| n["StopTimeout"].clone()),
                "StdinOnce": note.as_ref().is_some_and(|n| n["StdinOnce"] == true),
                "Labels": labels_of(note.as_ref()),
            },
            "RestartCount": st.as_ref().map_or(0, |s| s.restarts),
            "Driver": "overlayfs",
            "Platform": "linux",
            "LogPath": self.paths.stdout_log(id).display().to_string(),
            "HostConfig": note.as_ref().map(|n| n["HostConfig"].clone()).unwrap_or(json!({})),
            "NetworkSettings": {
                "IPAddress": ip,
                "Ports": ports,
                "Networks": networks_of(cfg.as_ref(), note.as_ref()),
            },
            "Mounts": mounts_of(note.as_ref()),
        });
        // Absent rather than empty when there is no check: a client
        // waiting on health tells the two apart.
        if let Some(h) = health.filter(|_| running) {
            out["State"]["Health"] = json!({ "Status": h, "FailingStreak": 0, "Log": [] });
        }
        if let Some(h) = healthcheck {
            out["Config"]["Healthcheck"] = h;
        }
        Some(out)
    }

    /// How long a stop waits before it kills. No time given means the
    /// one the container was made with (Compose's `stop_grace_period`),
    /// which is how long a database was promised to finish in.
    fn stop_time(&self, req: &http::Request, id: &str) -> String {
        req.param("t").filter(|t| !t.is_empty()).unwrap_or_else(|| {
            self.read_note(id)
                .and_then(|n| n["StopTimeout"].as_u64())
                .unwrap_or(10)
                .to_string()
        })
    }

    /// What a container has written, and that with its image under it,
    /// in bytes.
    // ponytail: the image's part is its layers as they were pulled,
    // compressed - the store does not keep what they unpack to.
    fn sizes(&self, id: &str) -> (u64, u64) {
        let written = Config::load(&self.paths, id)
            .ok()
            .and_then(|c| c.overlay_dir)
            .map_or(0, |d| {
                crate::du(
                    &std::path::Path::new(&d).join("upper"),
                    &mut crate::DU_BUDGET.clone(),
                )
            });
        let image = self
            .read_note(id)
            .and_then(|n| n["Image"].as_str().map(str::to_owned))
            .and_then(|i| self.docker_image_inspect(&i))
            .and_then(|i| i["Size"].as_u64())
            .unwrap_or(0);
        (written, written + image)
    }

    /// The health check's latest verdict, for a container that has one:
    /// the file the checker keeps beside the container.
    fn health(&self, id: &str) -> Option<String> {
        let h = std::fs::read_to_string(self.paths.dir(id).join("health")).ok()?;
        Some(h.trim().to_owned()).filter(|h| !h.is_empty())
    }

    /// `docker push`: this engine's `push`, its progress sent a line at
    /// a time. The credentials the client sends go to it in its
    /// environment, never on its command line.
    fn docker_push(
        &self,
        stream: &mut TcpStream,
        req: &http::Request,
        name: &str,
    ) -> std::io::Result<()> {
        use std::process::{Command, Stdio};
        let reference = match req.param("tag").filter(|t| !t.is_empty()) {
            Some(t) if !name.rsplit('/').next().is_some_and(|n| n.contains(':')) => {
                format!("{name}:{t}")
            }
            _ => name.to_owned(),
        };
        if !is_name(&reference) {
            return fail(stream, 400, &format!("not a valid reference: {reference}"));
        }
        if Store::new(Store::default_root())
            .platforms_of(&reference)
            .is_empty()
        {
            return fail(
                stream,
                404,
                &format!("An image does not exist locally with the tag: {reference}"),
            );
        }
        let auth = registry_auth(req);
        let mut cmd = Command::new(&self.exe);
        if let Some(root) = &self.root_arg {
            cmd.arg("--root").arg(root);
        }
        if let Some(auth) = auth {
            cmd.env("RUSTAINER_REGISTRY_AUTH", auth);
        }
        let mut child = cmd
            .args(["push", &reference])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        stream.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nApi-Version: {API_VERSION}\r\n\
                 Content-Type: application/json\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )?;
        let mut say = |v: Value| -> std::io::Result<()> {
            stream.write_all(format!("{v}\n").as_bytes())?;
            stream.flush()
        };
        say(json!({ "status": format!("The push refers to repository [{reference}]") }))?;
        if let Some(out) = child.stdout.take() {
            use std::io::BufRead;
            for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                say(json!({ "status": line }))?;
            }
        }
        let done = child.wait_with_output()?;
        match done.status.success() {
            true => Ok(()),
            false => {
                let why = String::from_utf8_lossy(&done.stderr).trim().to_owned();
                say(json!({ "errorDetail": { "message": why }, "error": why }))
            }
        }
    }

    /// The `prune` of containers, images, volumes or networks: remove
    /// what nothing is using, and say what went.
    fn docker_prune(
        &self,
        stream: &mut TcpStream,
        req: &http::Request,
        what: &str,
    ) -> std::io::Result<()> {
        let wanted = filters(req);
        // Filters this does not apply are refused: a prune that ignored
        // one would remove more than was asked for.
        let known: &[&str] = match what {
            "images" => &["dangling", "until", "label"],
            "volumes" => &["all", "label"],
            _ => &["until", "label"],
        };
        if let Some(bad) = wanted.keys().find(|k| !known.contains(&k.as_str())) {
            return fail(stream, 400, &format!("invalid filter '{bad}'"));
        }
        // Only what was made before a moment, and only what carries
        // every label asked for.
        let now = rustainer_core::state::now();
        let mut before = u64::MAX;
        for v in wanted.get("until").into_iter().flatten() {
            match until_of(v, now) {
                Some(at) => before = before.min(at),
                None => return fail(stream, 400, &format!("not a time or a duration: {v}")),
            }
        }
        let labels: Vec<String> = wanted.get("label").cloned().unwrap_or_default();
        let asked = |item: &Value, created: u64| {
            created < before && labels.iter().all(|l| has_label(&item["Labels"], l))
        };
        let yes = |key: &str| {
            wanted
                .get(key)
                .is_some_and(|v| v.iter().any(|x| x == "true" || x == "1"))
        };
        let no = |key: &str| {
            wanted
                .get(key)
                .is_some_and(|v| v.iter().any(|x| x == "false" || x == "0"))
        };
        let mut gone: Vec<String> = Vec::new();
        match what {
            "containers" => {
                for c in self.docker_ps(true) {
                    if matches!(
                        c["State"].as_str(),
                        Some("running" | "paused" | "restarting")
                    ) || !asked(&c, c["Created"].as_u64().unwrap_or(0))
                    {
                        continue;
                    }
                    let name = c["Names"][0]
                        .as_str()
                        .unwrap_or("")
                        .trim_start_matches('/')
                        .to_owned();
                    let removed =
                        !self.paths.dir(&name).exists() || self.capture(&["rm", &name]).0 == 0;
                    if removed {
                        let _ = std::fs::remove_file(self.note_path(&name));
                        gone.push(c["Id"].as_str().unwrap_or(&name).to_owned());
                    }
                }
                ok(
                    stream,
                    200,
                    &json!({ "ContainersDeleted": gone, "SpaceReclaimed": 0 }),
                )
            }
            "images" => {
                // An image with no name is one nothing here keeps, so
                // "dangling" finds none. With `-a` it is every image no
                // container was made from.
                if no("dangling") {
                    let store = Store::new(Store::default_root());
                    let used: Vec<Vec<String>> = self
                        .paths
                        .list()
                        .unwrap_or_default()
                        .iter()
                        .filter_map(|id| Config::load(&self.paths, id).ok().map(|c| c.layers))
                        .collect();
                    let waiting: Vec<String> = self
                        .created_only(&self.paths.list().unwrap_or_default())
                        .iter()
                        .filter_map(|(_, note)| note["Image"].as_str().map(str::to_owned))
                        .collect();
                    let listed = self.docker_images();
                    for (key, digest) in store.list().unwrap_or_default() {
                        let Some(name) = store.name_of(&key) else {
                            continue;
                        };
                        if !listed
                            .iter()
                            .find(|i| i["Id"] == digest.trim())
                            .is_some_and(|i| asked(i, i["Created"].as_u64().unwrap_or(0)))
                        {
                            continue;
                        }
                        let Some(image) = store.local(&name) else {
                            continue;
                        };
                        let layers: Vec<String> = image
                            .layers
                            .iter()
                            .map(|l| l.to_string_lossy().into_owned())
                            .collect();
                        let in_use = used.iter().any(|u| u.starts_with(&layers))
                            || waiting
                                .iter()
                                .any(|w| store.local(w).is_some_and(|i| i.digest == image.digest));
                        if !in_use && self.capture(&["rmi", &name]).0 == 0 {
                            gone.push(name);
                        }
                    }
                }
                let deleted: Vec<Value> = gone.iter().map(|n| json!({ "Untagged": n })).collect();
                ok(
                    stream,
                    200,
                    &json!({ "ImagesDeleted": deleted, "SpaceReclaimed": 0 }),
                )
            }
            "volumes" => {
                // Without `--all`, only volumes nobody named: the ones
                // made for a `-v /path`, which have an id for a name.
                // The engine refuses any a container still has.
                {
                    for v in self.docker_volumes() {
                        let name = v["Name"].as_str().unwrap_or("").to_owned();
                        let unnamed =
                            name.len() == 64 && name.chars().all(|c| c.is_ascii_hexdigit());
                        if (yes("all") || unnamed)
                            && asked(&v, 0)
                            && self.capture(&["volume", "rm", &name]).0 == 0
                        {
                            self.set_labels("volume", &name, &Value::Null);
                            gone.push(name);
                        }
                    }
                }
                ok(
                    stream,
                    200,
                    &json!({ "VolumesDeleted": gone, "SpaceReclaimed": 0 }),
                )
            }
            _ => {
                for n in self.docker_networks() {
                    let name = n["Name"].as_str().unwrap_or("").to_owned();
                    // The engine refuses one a container is still on.
                    // When a network was made is not kept: all of them
                    // are older than any moment asked about.
                    if !matches!(name.as_str(), "bridge" | "host" | "none")
                        && asked(&n, 0)
                        && self.capture(&["network", "rm", &name]).0 == 0
                    {
                        self.set_labels("network", &name, &Value::Null);
                        gone.push(name);
                    }
                }
                ok(stream, 200, &json!({ "NetworksDeleted": gone }))
            }
        }
    }

    /// `docker save`: this engine's `save`, sent as it is written.
    fn docker_save(&self, stream: &mut TcpStream, names: &[String]) -> std::io::Result<()> {
        let store = Store::new(Store::default_root());
        if let Some(bad) = names
            .iter()
            .find(|n| !is_name(n) || store.local(n).is_none())
        {
            return fail(stream, 404, &format!("No such image: {bad}"));
        }
        if names.is_empty() {
            return fail(stream, 400, "no image named");
        }
        let mut args = vec!["save"];
        args.extend(names.iter().map(String::as_str));
        self.docker_tar_from(stream, &args, "")
    }

    /// Send what a `rustainer` command writes, a tar, as it is written.
    fn docker_tar_from(
        &self,
        stream: &mut TcpStream,
        args: &[&str],
        headers: &str,
    ) -> std::io::Result<()> {
        use std::process::Stdio;
        let mut cmd = std::process::Command::new(&self.exe);
        if let Some(root) = &self.root_arg {
            cmd.arg("--root").arg(root);
        }
        let mut child = cmd
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()?;
        stream.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nApi-Version: {API_VERSION}\r\n\
                 Content-Type: application/x-tar\r\n{headers}Connection: close\r\n\r\n"
            )
            .as_bytes(),
        )?;
        if let Some(mut out) = child.stdout.take() {
            let _ = std::io::copy(&mut out, stream);
        }
        let _ = child.wait();
        stream.flush()
    }

    /// `docker cp`, both ways. The client asks what is at a path
    /// (`HEAD`), fetches it as a tar (`GET`), or sends a tar to unpack
    /// into a directory (`PUT`); each is this engine's own `cp`, which
    /// does the work from inside the container.
    fn docker_archive(
        &self,
        stream: &mut TcpStream,
        req: &http::Request,
        id: &str,
    ) -> std::io::Result<()> {
        use std::process::{Command, Stdio};
        if !self.paths.dir(id).exists() {
            return fail(stream, 404, &format!("No such container: {id}"));
        }
        let path = req.param("path").unwrap_or_default();
        let at = format!("{id}:{path}");
        if req.method == "PUT" {
            let mut cmd = Command::new(&self.exe);
            if let Some(root) = &self.root_arg {
                cmd.arg("--root").arg(root);
            }
            let mut child = cmd
                .args(["cp", "-", &at])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                let _ = req.send_body(&mut stdin);
            }
            let done = child.wait_with_output()?;
            return match done.status.success() {
                true => empty(stream, 200),
                false => fail(stream, 400, &String::from_utf8_lossy(&done.stderr)),
            };
        }
        let (code, stat, err) = self.capture(&["cp", "--stat", &at]);
        let Some(stat) = serde_json::from_slice::<Value>(&stat)
            .ok()
            .filter(|_| code == 0)
        else {
            let why = String::from_utf8_lossy(&err);
            return match why.contains("no such file") {
                true => fail(
                    stream,
                    404,
                    &format!("Could not find the file {path} in container {id}"),
                ),
                false => fail(stream, 409, &why),
            };
        };
        // The mode as Go spells one: permission bits low, the kind high.
        let mode = stat["mode"].as_u64().unwrap_or(0) as u32;
        let kind = match mode & 0o170000 {
            0o040000 => 1u32 << 31,
            0o120000 => 1 << 27,
            _ => 0,
        };
        let said = json!({
            "name": stat["name"], "size": stat["size"], "mode": kind | (mode & 0o777),
            "mtime": rfc3339(stat["mtime"].as_u64().unwrap_or(0)),
            "linkTarget": stat["linkTarget"],
        });
        let stat = format!(
            "X-Docker-Container-Path-Stat: {}\r\n",
            base64(said.to_string().as_bytes())
        );
        if req.method == "GET" {
            // Sent as it is read, however large it is.
            return self.docker_tar_from(stream, &["cp", &at, "-"], &stat);
        }
        stream.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nApi-Version: {API_VERSION}\r\n\
                 Content-Type: application/x-tar\r\n{stat}\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )?;
        stream.flush()
    }

    /// One sample of a container's counters, in Docker's shape. The
    /// CPU numbers are cumulative; a client makes a percentage from two
    /// samples, this one and the one before it, which travels with it.
    fn docker_sample(&self, id: &str, before: Option<&Value>) -> Value {
        let s = self.stats(id);
        // Every CPU's time, in nanoseconds: the first line of
        // /proc/stat, in ticks of a hundredth of a second.
        let system: u64 = std::fs::read_to_string("/proc/stat")
            .ok()
            .and_then(|t| {
                t.lines().next().map(|l| {
                    l.split_whitespace()
                        .skip(1)
                        .filter_map(|v| v.parse::<u64>().ok())
                        .sum::<u64>()
                })
            })
            .unwrap_or(0)
            * 10_000_000;
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        let cpu = json!({
            "cpu_usage": { "total_usage": s["cpu_usec"].as_u64().unwrap_or(0) * 1000 },
            "system_cpu_usage": system,
            "online_cpus": cpus,
        });
        // What the cgroup is charged when the memory controller is on,
        // and the sum of its processes' resident memory when it is not.
        let memory = s["memory_current"].as_u64().or(s["memory_rss"].as_u64());
        // No limit reads `max`; Docker then shows the machine's memory.
        let limit = s["memory_max"]
            .as_str()
            .and_then(|m| m.parse::<u64>().ok())
            .or_else(|| {
                let info = std::fs::read_to_string("/proc/meminfo").ok()?;
                let kb = info.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
                Some(kb.split_whitespace().next()?.parse::<u64>().ok()? * 1024)
            });
        let now = rfc3339(rustainer_core::state::now());
        json!({
            "read": now,
            "preread": before.map_or(json!("0001-01-01T00:00:00Z"), |b| b["read"].clone()),
            "name": format!("/{id}"),
            "id": docker_id(id, self.read_note(id).as_ref()),
            "cpu_stats": cpu,
            "precpu_stats": before.map_or(json!({}), |b| b["cpu_stats"].clone()),
            "memory_stats": { "usage": memory.unwrap_or(0), "limit": limit.unwrap_or(0), "stats": {} },
            "pids_stats": { "current": s["pids_current"].as_u64().unwrap_or(0) },
            "networks": { "eth0": {
                "rx_bytes": s["net_rx"].as_u64().unwrap_or(0),
                "tx_bytes": s["net_tx"].as_u64().unwrap_or(0),
            } },
            "blkio_stats": { "io_service_bytes_recursive": [
                { "major": 0, "minor": 0, "op": "read", "value": s["io_read"].as_u64().unwrap_or(0) },
                { "major": 0, "minor": 0, "op": "write", "value": s["io_write"].as_u64().unwrap_or(0) },
            ] },
        })
    }

    /// `docker stats`: a sample a second for as long as the client
    /// listens, or one and done.
    fn docker_stats(
        &self,
        stream: &mut TcpStream,
        req: &http::Request,
        id: &str,
    ) -> std::io::Result<()> {
        if !self.paths.dir(id).exists() {
            return fail(stream, 404, &format!("No such container: {id}"));
        }
        let first = self.docker_sample(id, None);
        if truthy(req.param("one-shot")) {
            return ok(stream, 200, &first);
        }
        let follow = req.param("stream").is_none_or(|v| truthy(Some(v)));
        stream.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nApi-Version: {API_VERSION}\r\n\
                 Content-Type: application/json\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )?;
        let mut before = first;
        loop {
            // The pause is a read with a deadline, so a client that
            // has gone is noticed here and not a second later.
            stream.set_read_timeout(Some(Duration::from_secs(1)))?;
            match stream.read(&mut [0u8; 1]) {
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                _ => return Ok(()),
            }
            let now = self.docker_sample(id, Some(&before));
            stream.write_all(format!("{now}\n").as_bytes())?;
            stream.flush()?;
            if !follow {
                return Ok(());
            }
            before = now;
        }
    }

    /// `docker top`: what runs in the container, read from `/proc` by
    /// asking which processes share its init's PID namespace.
    fn docker_top(&self, id: &str) -> Option<Value> {
        container_top(&self.paths, id)
    }
}

/// What runs in container `id`, in the shape of Docker's `top`. Here
/// and not behind the server: the command line prints the same list.
pub fn container_top(paths: &rustainer_core::state::Paths, id: &str) -> Option<Value> {
    {
        let st = State::load(paths, id).ok()?;
        if !matches!(st.observed_status(), Status::Running | Status::Created) {
            return None;
        }
        let ns = |pid: &str| std::fs::read_link(format!("/proc/{pid}/ns/pid")).ok();
        let theirs = ns(&st.init_pid?.to_string())?;
        let mut rows: Vec<(u32, Value)> = Vec::new();
        for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(pid) = name.parse::<u32>() else {
                continue;
            };
            if ns(&name).as_ref() != Some(&theirs) {
                continue;
            }
            let status =
                std::fs::read_to_string(format!("/proc/{name}/status")).unwrap_or_default();
            let field = |key: &str| {
                status
                    .lines()
                    .find_map(|l| l.strip_prefix(key))
                    .and_then(|v| v.split_whitespace().next())
                    .unwrap_or("?")
                    .to_owned()
            };
            let cmd = std::fs::read(format!("/proc/{name}/cmdline")).unwrap_or_default();
            let cmd = String::from_utf8_lossy(&cmd).replace('\0', " ");
            rows.push((
                pid,
                json!([field("Uid:"), name, field("PPid:"), cmd.trim_end()]),
            ));
        }
        rows.sort_by_key(|(pid, _)| *pid);
        Some(json!({
            "Titles": ["UID", "PID", "PPID", "CMD"],
            "Processes": rows.into_iter().map(|(_, r)| r).collect::<Vec<_>>(),
        }))
    }
}

impl Server {
    fn docker_exec_create(
        &self,
        stream: &mut TcpStream,
        req: &http::Request,
        id: &str,
    ) -> std::io::Result<()> {
        if !self.paths.dir(id).exists() {
            return match self.note_path(id).exists() {
                // Made and not started: there, but with nothing running
                // to join.
                true => fail(stream, 409, &format!("Container {id} is not running")),
                false => fail(stream, 404, &format!("No such container: {id}")),
            };
        }
        let mut spec: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
        if spec["Cmd"].as_array().is_none_or(Vec::is_empty) {
            return fail(stream, 400, "No exec command specified");
        }
        let mut b = [0u8; 8];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
        let eid: String = b.iter().map(|x| format!("{x:02x}")).collect();
        spec["Container"] = json!(id);
        std::fs::write(self.note_path(&format!("exec-{eid}")), spec.to_string())?;
        ok(stream, 201, &json!({ "Id": eid }))
    }

    /// Run the command on streams the client holds the other ends of:
    /// a terminal for `-t`, pipes otherwise, stdin carried if asked.
    fn docker_exec_start(
        &self,
        stream: &mut TcpStream,
        req: &http::Request,
        eid: &str,
    ) -> std::io::Result<()> {
        let name = format!("exec-{eid}");
        let Some(mut spec) = self.read_note(&name) else {
            return fail(stream, 404, &format!("No such exec instance: {eid}"));
        };
        let start: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        let tty = spec["Tty"] == true;
        let stdin = spec["AttachStdin"] == true;
        let mut cmd = std::process::Command::new(&self.exe);
        if let Some(root) = &self.root_arg {
            cmd.arg("--root").arg(root);
        }
        cmd.arg("exec");
        match (tty, stdin) {
            (true, _) => drop(cmd.arg("-it")),
            (false, true) => drop(cmd.arg("-i")),
            (false, false) => {}
        }
        let strs = |v: &Value| -> Vec<String> {
            v.as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        };
        for e in strs(&spec["Env"]) {
            cmd.arg("-e").arg(e);
        }
        for (key, flag) in [("User", "--user"), ("WorkingDir", "--workdir")] {
            if let Some(v) = spec[key].as_str().filter(|v| !v.is_empty()) {
                cmd.arg(flag).arg(v);
            }
        }
        cmd.arg(spec["Container"].as_str().unwrap_or(""));
        cmd.args(strs(&spec["Cmd"]));
        if start["Detach"] == true {
            use std::process::Stdio;
            let mut child = cmd
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            std::thread::spawn(move || drop(child.wait()));
            return empty(stream, 200);
        }
        let w = wires(tty)?;
        let [i, o, e] = w.child;
        let mut child = cmd.stdin(i).stdout(o).stderr(e).spawn()?;
        // This server's copies of the child's ends, or the output never ends.
        drop(cmd);
        if tty {
            locked(&TERMINALS).insert(name.clone(), w.out.try_clone()?);
        }
        hijack(stream, req, tty)?;
        relay(stream, w.input, w.out, w.err, stdin);
        locked(&TERMINALS).remove(&name);
        let status = child.wait()?;
        // Written before the connection closes: the client asks for the
        // exit code the moment it does.
        spec["ExitCode"] = json!(status.code().unwrap_or(-1));
        std::fs::write(self.note_path(&name), spec.to_string())?;
        stream.shutdown(std::net::Shutdown::Both)
    }

    /// `docker events`: this engine's own event log, followed, each line
    /// put into Docker's words. From now on unless `since` says
    /// otherwise; until the client leaves or `until` passes.
    fn docker_events(&self, stream: &mut TcpStream, req: &http::Request) -> std::io::Result<()> {
        let secs = |k| {
            req.param(k)
                .and_then(|v| v.split('.').next().and_then(|s| s.parse::<u64>().ok()))
        };
        let (since, until) = (secs("since"), secs("until"));
        let wanted = filters(req);
        let known: [Test; 5] = [
            ("type", |e, v| e["Type"] == *v),
            ("event", |e, v| e["Action"] == *v),
            ("container", |e, v| {
                e["Type"] == "container"
                    && (e["Actor"]["Attributes"]["name"] == *v
                        || e["Actor"]["ID"].as_str().is_some_and(|i| i.starts_with(v)))
            }),
            ("image", |e, v| {
                e["Type"] == "image" && e["Actor"]["ID"] == *v
            }),
            ("label", |e, v| has_label(&e["Actor"]["Attributes"], v)),
        ];
        if let Err(e) = keep(Vec::new(), &wanted, &known) {
            return fail(stream, 400, &e);
        }
        let path = rustainer_core::events::path(&self.paths);
        let mut at = match since {
            Some(_) => 0,
            None => std::fs::metadata(&path).map_or(0, |m| m.len()),
        };
        stream.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nApi-Version: {API_VERSION}\r\n\
                 Content-Type: application/json\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )?;
        stream.flush()?;
        // The pause between looks is a read with a deadline: nothing is
        // expected, so anything but a timeout is the client leaving.
        stream.set_read_timeout(Some(Duration::from_millis(200)))?;
        loop {
            let len = std::fs::metadata(&path).map_or(0, |m| m.len());
            if len < at {
                // The log was rotated by truncation.
                at = 0;
            }
            if len > at
                && let Ok(mut f) = File::open(&path)
            {
                f.seek(SeekFrom::Start(at))?;
                let mut text = String::new();
                f.take(len - at).read_to_string(&mut text)?;
                // Only whole lines: a writer may be halfway through one.
                let whole = text.rfind('\n').map_or(0, |i| i + 1);
                at += whole as u64;
                for line in text[..whole].lines() {
                    let Ok(e) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    let when = e["at"].as_u64().unwrap_or(0);
                    if since.is_some_and(|s| when < s) || until.is_some_and(|u| when > u) {
                        continue;
                    }
                    let mut said = docker_event(&e);
                    // A container's labels travel with its events, which
                    // is how a client follows only its own.
                    if said["Type"] == "container" {
                        let name = e["id"].as_str().unwrap_or("");
                        let note = self.read_note(name);
                        // ponytail: once its note is removed the id is
                        // the name in hex again, so a `destroy` can
                        // carry another id than the `create` did. The
                        // name attribute is the one that holds.
                        let id = json!(docker_id(name, note.as_ref()));
                        said["Actor"]["ID"] = id.clone();
                        said["id"] = id;
                        if let Some(note) = note {
                            for (k, v) in note["Labels"].as_object().into_iter().flatten() {
                                said["Actor"]["Attributes"][k] = v.clone();
                            }
                            said["Actor"]["Attributes"]["image"] = note["Image"].clone();
                        }
                    }
                    for said in keep(vec![said], &wanted, &known).unwrap_or_default() {
                        stream.write_all(format!("{said}\n").as_bytes())?;
                    }
                }
                stream.flush()?;
            }
            let now = rustainer_core::state::now();
            if until.is_some_and(|u| now > u) {
                return Ok(());
            }
            match stream.read(&mut [0u8; 1]) {
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                _ => return Ok(()),
            }
        }
    }

    /// `docker build`, as the classic builder sends it: the context as a
    /// tar in the body, everything else in the query. Unpacked, built by
    /// this engine's own `build`, and its output sent back a line at a
    /// time as it is produced.
    fn docker_build(&self, stream: &mut TcpStream, req: &http::Request) -> std::io::Result<()> {
        use std::process::{Command, Stdio};
        let mut b = [0u8; 8];
        File::open("/dev/urandom")?.read_exact(&mut b)?;
        let dir = std::env::temp_dir().join(format!(
            "rustainer-build-{}",
            b.iter().map(|x| format!("{x:02x}")).collect::<String>()
        ));
        std::fs::create_dir_all(&dir)?;
        // Removed however this function is left.
        struct Gone(PathBuf);
        impl Drop for Gone {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _gone = Gone(dir.clone());
        // `tar` itself refuses members that would land outside `dir`.
        // Compose sends its context gzipped, and `tar` only works that
        // out for itself when it reads a file it can seek in.
        let unzip: &[&str] = if req.body_starts_with(&[0x1f, 0x8b]) {
            &["-z"]
        } else {
            &[]
        };
        let mut tar = Command::new("tar")
            .arg("-x")
            .args(unzip)
            .arg("-C")
            .arg(&dir)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = tar.stdin.take() {
            let _ = req.send_body(&mut stdin);
        }
        let unpacked = tar.wait_with_output()?;
        if !unpacked.status.success() {
            let why = String::from_utf8_lossy(&unpacked.stderr);
            return fail(stream, 400, &format!("unpacking the build context: {why}"));
        }

        let mut cmd = Command::new(&self.exe);
        if let Some(root) = &self.root_arg {
            cmd.arg("--root").arg(root);
        }
        cmd.arg("build");
        // `-t a -t b`: built under the first name, and given the rest
        // once it is there.
        let mut names = req
            .query
            .split('&')
            .filter_map(|kv| kv.strip_prefix("t="))
            .map(http::percent_decode)
            .filter(|t| is_name(t));
        let tag = names.next();
        let more: Vec<String> = names.collect();
        if let Some(t) = &tag {
            cmd.arg("-t").arg(t);
        }
        // A name inside the context, never a way out of it.
        let file = req
            .param("dockerfile")
            .filter(|f| is_name(f) && !f.split('/').any(|p| p == ".."))
            .unwrap_or_else(|| "Dockerfile".into());
        cmd.arg("-f").arg(dir.join(file));
        let args: Value = req
            .param("buildargs")
            .and_then(|a| serde_json::from_str(&a).ok())
            .unwrap_or(Value::Null);
        for (k, v) in args.as_object().into_iter().flatten() {
            if let Some(v) = v.as_str() {
                cmd.arg("--build-arg").arg(format!("{k}={v}"));
            }
        }
        if let Some(t) = req.param("target").filter(|t| is_name(t)) {
            cmd.arg("--target").arg(t);
        }
        if let Some(n) = req
            .param("networkmode")
            .filter(|n| is_name(n) && n != "default")
        {
            cmd.arg("--network").arg(n);
        }
        if truthy(req.param("nocache")) {
            cmd.arg("--no-cache");
        }
        cmd.arg(&dir);

        // One pipe for both outputs, so the lines arrive in the order
        // they were written.
        let (mut out, w) = std::io::pipe()?;
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(w.try_clone()?)
            .stderr(w)
            .spawn()?;
        drop(cmd);
        stream.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nApi-Version: {API_VERSION}\r\n\
                 Content-Type: application/json\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )?;
        let mut say = |v: Value| {
            stream
                .write_all(format!("{v}\r\n").as_bytes())
                .and_then(|()| stream.flush())
        };
        let mut buf = vec![0u8; 8192];
        let mut last = String::new();
        while let Ok(n) = out.read(&mut buf)
            && n > 0
        {
            let text = String::from_utf8_lossy(&buf[..n]).into_owned();
            if let Some(l) = text.lines().rfind(|l| !l.trim().is_empty()) {
                last = l.trim().to_owned();
            }
            say(json!({ "stream": text }))?;
        }
        if child.wait()?.success() {
            let Some(t) = tag else {
                return Ok(());
            };
            say(json!({ "stream": format!("Successfully tagged {t}\n") }))?;
            for other in &more {
                let (code, _, err) = self.capture(&["tag", &t, other]);
                if code != 0 {
                    let why = String::from_utf8_lossy(&err).trim().to_owned();
                    return say(json!({ "errorDetail": { "message": why }, "error": why }));
                }
                say(json!({ "stream": format!("Successfully tagged {other}\n") }))?;
            }
            Ok(())
        } else {
            say(json!({ "errorDetail": { "message": last }, "error": last }))
        }
    }

    /// The three built-in modes and every network that was created,
    /// read from where `network create` records them.
    fn docker_networks(&self) -> Vec<Value> {
        let labels = |name: &str| self.labels("network", name);
        let shape = |name: &str, driver: &str, ipam: Value, internal: bool| {
            json!({
                "Name": name, "Id": name, "Created": rfc3339(0), "Scope": "local",
                "Driver": driver, "EnableIPv6": false, "Internal": internal,
                "Attachable": false, "Ingress": false, "Containers": {}, "Options": {},
                "Labels": labels(name), "IPAM": { "Driver": "default", "Config": ipam },
            })
        };
        let mut out = vec![
            shape("bridge", "bridge", json!([]), false),
            shape("host", "host", json!([]), false),
            shape("none", "null", json!([]), false),
        ];
        let mut made = Vec::new();
        let dir = Store::default_root().join("networks");
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let Some(n) = std::fs::read(e.path())
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            else {
                continue;
            };
            let (Some(name), Some(gw)) = (n["name"].as_str(), n["gateway"].as_str()) else {
                continue;
            };
            // The network's own address, not its gateway's.
            let prefix = n["prefix"].as_u64().unwrap_or(24).min(32) as u32;
            let base = gw
                .parse::<std::net::Ipv4Addr>()
                .map(|g| u32::from(g) & u32::MAX.checked_shl(32 - prefix).unwrap_or(0))
                .map(std::net::Ipv4Addr::from)
                .map_or_else(|_| gw.to_owned(), |a| a.to_string());
            made.push(shape(
                name,
                "bridge",
                json!([{ "Subnet": format!("{base}/{prefix}"), "Gateway": gw }]),
                n["internal"] == true,
            ));
        }
        made.sort_by_key(|n| n["Name"].as_str().map(str::to_owned));
        out.extend(made);
        out
    }

    fn docker_volumes(&self) -> Vec<Value> {
        let dir = Store::default_root().join("volumes");
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if !e.path().is_dir() {
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            out.push(json!({
                "Labels": self.labels("volume", &name),
                "Name": name, "Driver": "local",
                "Mountpoint": e.path().display().to_string(),
                // Birth time where the filesystem keeps one.
                "CreatedAt": rfc3339(
                    e.metadata()
                        .ok()
                        .and_then(|m| m.created().or(m.modified()).ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_secs()),
                ),
                "Options": {}, "Scope": "local",
            }));
        }
        out.sort_by_key(|v| v["Name"].as_str().map(str::to_owned));
        out
    }

    fn docker_images(&self) -> Vec<Value> {
        let store = Store::new(Store::default_root());
        self.images()
            .as_array()
            .into_iter()
            .flatten()
            .map(|i| {
                let name = i["name"].as_str().or(i["reference"].as_str()).unwrap_or("");
                // Pulled by digest: listed by it, and by its tag only
                // if one was given as well.
                let (tags, digests) = match name.split_once('@') {
                    Some((named, digest)) => (
                        Some(named)
                            .filter(|n| repository(n) != *n)
                            .into_iter()
                            .collect(),
                        vec![format!("{}@{digest}", repository(named))],
                    ),
                    None => (vec![name], Vec::new()),
                };
                json!({
                    "Id": i["digest"],
                    "RepoTags": tags,
                    "RepoDigests": digests,
                    // No date of its own: when it was named here.
                    "Created": match unix_of(i["created"].as_str().unwrap_or("")) {
                        0 => i["reference"]
                            .as_str()
                            .and_then(|r| store.tagged_at(r))
                            .unwrap_or(0),
                        at => at,
                    },
                    // What a pull transfers: the layers, compressed.
                    "Size": i["compressed_size"].as_u64().unwrap_or(0),
                    "SharedSize": -1,
                    "Containers": -1,
                    "Labels": store.labels(name),
                })
            })
            .collect()
    }

    fn docker_image_inspect(&self, name: &str) -> Option<Value> {
        let store = Store::new(Store::default_root());
        let image = store.local(name)?;
        let doc = store
            .config_json(name)
            .and_then(|c| serde_json::from_slice::<Value>(&c).ok())
            .unwrap_or(Value::Null);
        let created = doc["created"]
            .as_str()
            .map(unix_of)
            .filter(|at| *at > 0)
            .or_else(|| store.tagged_at(name))
            .unwrap_or(0);
        // The image's own record of how to run it is already in the
        // shape a client asks for: labels, health check, ports, all of it.
        let mut config = Some(doc["config"].clone())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        config["Env"] = json!(image.env);
        config["Cmd"] = json!(image.cmd);
        config["Entrypoint"] = json!(image.entrypoint);
        config["WorkingDir"] = json!(image.working_dir.unwrap_or_default());
        config["User"] = json!(image.user.unwrap_or_default());
        let size = self
            .docker_images()
            .iter()
            .find(|i| i["Id"] == image.digest.as_str())
            .map_or(json!(0), |i| i["Size"].clone());
        Some(json!({
            "Id": image.digest,
            "RepoTags": [name],
            "RepoDigests": [],
            "Created": rfc3339(created),
            "Metadata": { "LastTagTime": rfc3339(created) },
            "Os": "linux",
            "Architecture": doc["architecture"].as_str().unwrap_or(arch()),
            "Config": config,
            "RootFS": { "Type": "layers", "Layers": image.diff_ids },
            "Size": size,
        }))
    }

    fn docker_pull(&self, stream: &mut TcpStream, req: &http::Request) -> std::io::Result<()> {
        // `docker import`: the body is a root filesystem, not a name.
        if req.param("fromSrc").as_deref() == Some("-") {
            use std::process::Stdio;
            let name = match (req.param("repo"), req.param("tag")) {
                (Some(r), Some(t)) if !t.is_empty() => format!("{r}:{t}"),
                (Some(r), _) => r,
                _ => String::new(),
            };
            if !is_name(&name) {
                return fail(
                    stream,
                    400,
                    "this engine imports only under a name: docker import FILE NAME",
                );
            }
            let mut cmd = std::process::Command::new(&self.exe);
            if let Some(root) = &self.root_arg {
                cmd.arg("--root").arg(root);
            }
            cmd.arg("import");
            for change in req
                .query
                .split('&')
                .filter_map(|kv| kv.strip_prefix("changes="))
            {
                cmd.arg(format!("--change={}", http::percent_decode(change)));
            }
            let mut child = cmd
                .args(["-", &name])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                let _ = req.send_body(&mut stdin);
            }
            let done = child.wait_with_output()?;
            let line = match done.status.success() {
                true => json!({ "status": String::from_utf8_lossy(&done.stdout).trim() }),
                false => {
                    let why = String::from_utf8_lossy(&done.stderr).trim().to_owned();
                    json!({ "errorDetail": { "message": why }, "error": why })
                }
            };
            return send(
                stream,
                200,
                "application/json",
                format!("{line}\n").as_bytes(),
            );
        }
        let Some(image) = req.param("fromImage").filter(|i| !i.is_empty()) else {
            return fail(stream, 400, "fromImage is required");
        };
        // A digest is part of the name already; a tag arrives beside it.
        let reference = match req.param("tag").filter(|t| !t.is_empty()) {
            Some(t) if t.starts_with("sha256:") => format!("{image}@{t}"),
            Some(t) if !image.contains('@') => format!("{image}:{t}"),
            _ => image,
        };
        if !is_name(&reference) {
            return fail(stream, 400, &format!("not a valid reference: {reference}"));
        }
        let (code, _, err) = self.capture_as(registry_auth(req), &["pull", &reference]);
        // One JSON object a line, which is what a client reads as
        // progress - the last of them being the verdict.
        let body = match code {
            0 => format!(
                "{}\n{}\n",
                json!({ "status": format!("Pulling from {reference}") }),
                json!({ "status": format!("Status: Downloaded newer image for {reference}") })
            ),
            _ => {
                let message = String::from_utf8_lossy(&err).trim().to_owned();
                format!(
                    "{}\n",
                    json!({ "errorDetail": { "message": message }, "error": message })
                )
            }
        };
        send(stream, 200, "application/json", body.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_and_patterns() {
        let times = [(0, 1_500_000), (10, 61_000_001)];
        assert_eq!(
            stamped(&times, 4, b"x"),
            b"1970-01-01T00:00:01.500000000Z x"
        );
        assert_eq!(
            stamped(&times, 10, b"y"),
            b"1970-01-01T00:01:01.000001000Z y"
        );
        assert_eq!(micros(Some("0".into())), None);
        assert_eq!(micros(Some("1.5".into())), Some(1_500_000));
        assert_eq!(until_of("90", 1000), Some(90));
        assert_eq!(until_of("1h30m", 10_000), Some(10_000 - 5400));
        assert_eq!(until_of("10s", 5), Some(0));
        assert_eq!(until_of("1970-01-02T00:00:00", 0), Some(86400));
        assert_eq!(until_of("soon", 0), None);
        assert_eq!(until_of("5x", 0), None);
        assert_eq!(unix_of("1970-01-02T00:00:01Z"), 86401);
        assert_eq!(
            rfc3339(unix_of("2024-02-29T23:59:58Z")),
            "2024-02-29T23:59:58Z"
        );
        assert_eq!(unix_of("not a time"), 0);
        assert!(glob("alp*:3.*", "alpine:3.20") && glob("*", "") && glob("a", "a"));
        assert!(!glob("alp*:4*", "alpine:3.20") && !glob("a", "ab"));
        assert_eq!(repository("host:5000/a/b:1"), "host:5000/a/b");
        assert_eq!(repository("host:5000/a/b"), "host:5000/a/b");
    }

    #[test]
    fn a_create_request_becomes_the_run_it_describes() {
        let spec = json!({
            "Image": "nginx:1.27", "Cmd": ["-g", "daemon off;"], "Entrypoint": ["nginx", "-q"],
            "Env": ["A=1"], "WorkingDir": "/srv", "User": "101",
            "HostConfig": {
                "NetworkMode": "default", "Binds": ["/host:/data:ro"],
                "PortBindings": { "80/tcp": [{ "HostIp": "127.0.0.1", "HostPort": "8080" }],
                                  "53/udp": [{ "HostPort": "53" }] },
                "Memory": 67108864u64, "NanoCpus": 1500000000u64, "ReadonlyRootfs": true,
                "RestartPolicy": { "Name": "on-failure", "MaximumRetryCount": 3 },
                "CapDrop": ["ALL"],
            }
        });
        let a = Server::run_args("web", &spec);
        let has = |w: &[&str]| a.windows(w.len()).any(|x| x == w);
        assert_eq!(&a[..4], ["run", "-d", "--name", "web"]);
        assert!(has(&["-p", "127.0.0.1:8080:80"]));
        assert!(
            !a.iter().any(|x| x.contains("53")),
            "udp is not published: {a:?}"
        );
        assert!(has(&["-v", "/host:/data:ro"]));
        assert!(has(&["-e", "A=1"]) && has(&["--workdir", "/srv"]) && has(&["--user", "101"]));
        assert!(has(&["--memory", "67108864"]) && has(&["--cpus", "1.5"]));
        assert!(has(&["--restart", "on-failure:3"]) && has(&["--cap-drop", "ALL"]));
        assert!(a.contains(&"--read-only".to_owned()) && !a.contains(&"--network".to_owned()));
        // The entrypoint's first word replaces the image's; the rest
        // goes in front of the command, after the image name.
        assert!(has(&["--entrypoint", "nginx"]));
        assert_eq!(&a[a.len() - 4..], ["nginx:1.27", "-q", "-g", "daemon off;"]);
    }

    #[test]
    fn a_name_from_a_request_is_never_a_flag_or_a_way_out() {
        for ok in [
            "web",
            "a1b2c3",
            "nginx:1.27",
            "ghcr.io/o/r@sha256:ab",
            "my_app-1",
        ] {
            assert!(is_name(ok), "{ok}");
        }
        for bad in [
            "",
            "--privileged",
            "-f",
            "..",
            ".hidden",
            "a b",
            "a;b",
            "$(x)",
        ] {
            assert!(!is_name(bad), "{bad}");
        }
    }

    #[test]
    fn a_filter_keeps_what_was_asked_for_and_refuses_what_it_does_not_know() {
        let items = || {
            vec![
                json!({ "Id": "web", "Labels": { "app": "shop", "tier": "front" } }),
                json!({ "Id": "db", "Labels": { "app": "shop" } }),
                json!({ "Id": "other", "Labels": {} }),
            ]
        };
        let known: [Test; 2] = [
            BY_LABEL,
            ("name", |c, v| {
                name_matches(c["Id"].as_str().unwrap_or(""), v)
            }),
        ];
        let ids = |f: &[(&str, &[&str])]| {
            let f = f
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.iter().map(|s| (*s).to_owned()).collect()))
                .collect();
            keep(items(), &f, &known).map(|l| {
                l.iter()
                    .map(|c| c["Id"].as_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(ids(&[]).unwrap(), ["web", "db", "other"]);
        assert_eq!(ids(&[("label", &["app=shop"])]).unwrap(), ["web", "db"]);
        assert_eq!(ids(&[("label", &["tier"])]).unwrap(), ["web"]);
        assert_eq!(ids(&[("label", &["app=bank"])]).unwrap(), [""; 0]);
        // Two labels are both wanted, not either.
        assert_eq!(
            ids(&[("label", &["app=shop", "tier=front"])]).unwrap(),
            ["web"]
        );
        assert_eq!(ids(&[("name", &["web", "db"])]).unwrap(), ["web", "db"]);
        // Both filters must hold.
        assert_eq!(
            ids(&[("label", &["app=shop"]), ("name", &["^/db$"])]).unwrap(),
            ["db"]
        );
        // Anchors mean what they say; without them, anywhere will do.
        assert_eq!(ids(&[("name", &["^/d$"])]).unwrap(), [""; 0]);
        assert_eq!(ids(&[("name", &["the"])]).unwrap(), ["other"]);
        assert!(ids(&[("ancestor", &["alpine"])]).is_err());
    }

    #[test]
    fn an_id_is_the_notes_or_the_name_in_hex() {
        let id = docker_id("web", None);
        assert_eq!(id.len(), 64);
        assert!(id.starts_with("776562000000"));
        assert_ne!(id[..12], docker_id("web2", None)[..12]);
        assert_eq!(docker_id("web", Some(&json!({ "Id": "abc" }))), "abc");
    }

    #[test]
    fn base64_reads_back() {
        for plain in [
            &b""[..],
            b"f",
            b"fo",
            b"foo",
            b"foobar",
            &[0xfb, 0xff, 0x00],
        ] {
            assert_eq!(unbase64(&base64(plain)).as_deref(), Some(plain));
        }
        assert_eq!(unbase64("Zm9v").as_deref(), Some(&b"foo"[..]));
        assert_eq!(unbase64("Zg").as_deref(), Some(&b"f"[..]));
        assert!(unbase64("Z").is_none());
        assert!(unbase64("Zm9v!").is_none());
    }

    #[test]
    fn base64_is_base64() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(&[0xfb, 0xff]), "+/8=");
    }

    #[test]
    fn a_tail_starts_where_the_last_lines_do() {
        assert_eq!(tail_start(b"a\nb\nc\n", 1), 4);
        assert_eq!(tail_start(b"a\nb\nc\n", 2), 2);
        assert_eq!(tail_start(b"a\nb\nc", 1), 4);
        assert_eq!(tail_start(b"a\nb\nc\n", 9), 0);
        assert_eq!(tail_start(b"a\nb\n", 0), 4);
        assert_eq!(tail_start(b"", 3), 0);
    }

    #[test]
    fn an_event_is_said_in_dockers_words() {
        let e = docker_event(&json!({ "at": 7, "kind": "remove", "id": "web", "detail": {} }));
        assert_eq!(
            (e["Type"].as_str(), e["Action"].as_str()),
            (Some("container"), Some("destroy"))
        );
        assert_eq!(e["Actor"]["Attributes"]["name"], "web");
        assert_eq!(e["timeNano"], 7_000_000_000u64);
        let e = docker_event(&json!({ "at": 7, "kind": "network-create", "id": "n" }));
        assert_eq!(
            (e["Type"].as_str(), e["Action"].as_str()),
            (Some("network"), Some("create"))
        );
    }

    #[test]
    fn a_timestamp_is_written_the_way_docker_writes_one() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
    }
}
