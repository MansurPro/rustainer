//! BuildKit's protocol, as far as `docker build` goes.
//!
//! Since Docker 23 `docker build` is `docker buildx build`, and buildx
//! does not send a tar to `POST /build`. It opens two connections and
//! speaks gRPC on both. On `/grpc` it is the client: it asks what the
//! builder can do, starts a build (`Control.Solve`), listens for
//! progress (`Control.Status`), and through a second service
//! (`LLBBridge`) asks the builder to run the Dockerfile frontend. On
//! `/session` the roles are reversed - the daemon is the client, and
//! asks buildx for the Dockerfile and the build context, file by file
//! (`FileSync.DiffCopy`).
//!
//! This is that conversation with this engine's own builder at the
//! other end of it. BuildKit proper turns a Dockerfile into a graph of
//! operations and solves the graph; none of that is here, and none of
//! it is asked for: buildx names the frontend (`dockerfile.v0`) and
//! its options, and what comes back is a reference to a result. So the
//! Dockerfile and context are fetched into a directory, `rustainer
//! build` builds them, and its output is sent as the build's log.
//!
//! The message shapes were read off a real build against Docker 28
//! (`moby/buildkit` v0.25), and are written out by hand below: a dozen
//! small protobuf messages do not justify a code generator and the
//! async runtime the usual one assumes.
// ponytail: one frontend (dockerfile.v0), a context that is a local
// directory, a tar archive or a Git repository, one exporter (the
// image store). Other URL contexts, cache export and multi-platform builds are refused
// by name or ignored; each is an
// option to read and a flag to pass when the builder underneath has it.

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::net::TcpStream;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::buildkit_caps;
use crate::h2::{self, Headers, Stream};

// --- protobuf, the little of it ---------------------------------------------

/// A protobuf message being written.
#[derive(Default)]
struct Pb(Vec<u8>);

impl Pb {
    fn varint(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.0.push(v as u8 | 0x80);
            v >>= 7;
        }
        self.0.push(v as u8);
    }
    fn uint(mut self, field: u32, v: u64) -> Self {
        if v != 0 {
            self.varint(u64::from(field) << 3);
            self.varint(v);
        }
        self
    }
    fn bytes(mut self, field: u32, v: &[u8]) -> Self {
        self.varint(u64::from(field) << 3 | 2);
        self.varint(v.len() as u64);
        self.0.extend_from_slice(v);
        self
    }
    fn string(self, field: u32, v: &str) -> Self {
        match v.is_empty() {
            true => self,
            false => self.bytes(field, v.as_bytes()),
        }
    }
    fn message(self, field: u32, m: &Pb) -> Self {
        self.bytes(field, &m.0)
    }
    /// One entry of a `map<string, string>`.
    fn entry(self, field: u32, k: &str, v: &str) -> Self {
        self.message(field, &Pb::default().string(1, k).string(2, v))
    }
}

enum Field<'a> {
    Int(u64),
    Bytes(&'a [u8]),
}

/// The fields of a message, in order. `None` if it is not one.
fn fields(mut buf: &[u8]) -> Option<Vec<(u32, Field<'_>)>> {
    fn varint(buf: &mut &[u8]) -> Option<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let (b, rest) = buf.split_first()?;
            *buf = rest;
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    }
    let mut out = Vec::new();
    while !buf.is_empty() {
        let key = varint(&mut buf)?;
        let field = u32::try_from(key >> 3).ok()?;
        match key & 7 {
            0 => out.push((field, Field::Int(varint(&mut buf)?))),
            2 => {
                let len = usize::try_from(varint(&mut buf)?).ok()?;
                if len > buf.len() {
                    return None;
                }
                let (v, rest) = buf.split_at(len);
                buf = rest;
                out.push((field, Field::Bytes(v)));
            }
            1 => buf = buf.get(8..)?,
            5 => buf = buf.get(4..)?,
            _ => return None,
        }
    }
    Some(out)
}

fn text(v: &[u8]) -> String {
    String::from_utf8_lossy(v).into_owned()
}

/// The entries of a `map<string, string>` field.
fn map_of(msg: &[(u32, Field<'_>)], field: u32) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (f, v) in msg {
        if let (true, Field::Bytes(entry)) = (*f == field, v) {
            let (mut k, mut val) = (String::new(), String::new());
            for (ef, ev) in fields(entry).unwrap_or_default() {
                match (ef, ev) {
                    (1, Field::Bytes(b)) => k = text(b),
                    (2, Field::Bytes(b)) => val = text(b),
                    _ => {}
                }
            }
            out.push((k, val));
        }
    }
    out
}

fn string_of(msg: &[(u32, Field<'_>)], field: u32) -> String {
    msg.iter()
        .find_map(|(f, v)| match (f, v) {
            (f, Field::Bytes(b)) if *f == field => Some(text(b)),
            _ => None,
        })
        .unwrap_or_default()
}

// --- builds in progress -----------------------------------------------------

/// What `Control.Solve` asked for.
#[derive(Clone, Default)]
struct Asked {
    session: String,
    /// The image name to give the result, if one was asked for.
    name: String,
}

#[derive(Default)]
struct Progress {
    /// Encoded `StatusResponse` messages, in the order they happened.
    status: Vec<Vec<u8>>,
    /// No more status will come.
    finished: bool,
    asked: Option<Asked>,
    /// What the frontend's run came to: what to tell the exporter.
    built: Option<Result<Vec<(String, String)>, String>>,
    /// The client has said the frontend is done.
    returned: bool,
    /// The client asked for a build graph to be solved, which is only
    /// ever pretended: see `LLBBridge/Solve`.
    graph: bool,
}

/// One build, shared by the several calls that are about it.
#[derive(Default)]
struct Build {
    progress: Mutex<Progress>,
    moved: Condvar,
}

impl Build {
    fn lock(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn update(&self, change: impl FnOnce(&mut Progress)) {
        change(&mut self.lock());
        self.moved.notify_all();
    }
    /// Wait until `ready` gives something, or too long has passed.
    fn wait<T>(
        &self,
        limit: Duration,
        mut ready: impl FnMut(&mut Progress) -> Option<T>,
    ) -> Option<T> {
        let until = std::time::Instant::now() + limit;
        let mut p = self.lock();
        loop {
            if let Some(v) = ready(&mut p) {
                return Some(v);
            }
            let left = until.checked_duration_since(std::time::Instant::now())?;
            p = self
                .moved
                .wait_timeout(p, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

fn builds() -> &'static Mutex<HashMap<String, Arc<Build>>> {
    static BUILDS: OnceLock<Mutex<HashMap<String, Arc<Build>>>> = OnceLock::new();
    BUILDS.get_or_init(Default::default)
}

fn build_for(reference: &str) -> Arc<Build> {
    let mut all = builds().lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(all.entry(reference.to_owned()).or_default())
}

fn sessions() -> &'static Mutex<HashMap<String, Arc<h2::Client>>> {
    static SESSIONS: OnceLock<Mutex<HashMap<String, Arc<h2::Client>>>> = OnceLock::new();
    SESSIONS.get_or_init(Default::default)
}

/// How long a build may run before the calls waiting on it give up.
const BUILD_LIMIT: Duration = Duration::from_secs(4 * 3600);

// --- progress, in BuildKit's words -------------------------------------------

fn now() -> Pb {
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    Pb::default()
        .uint(1, t.as_secs())
        .uint(2, u64::from(t.subsec_nanos()))
}

/// One step of a build as the client draws it: a line with a name, a
/// clock, and an outcome.
struct Vertex {
    digest: String,
    name: String,
    started: Pb,
}

impl Vertex {
    fn start(build: &Build, name: &str) -> Self {
        // A vertex is known by a digest. Nothing is hashed here to
        // deserve one, so it is the digest of the name and the time.
        let seed = format!("{name}{:?}", SystemTime::now());
        let v = Self {
            digest: rustainer_image::registry::sha256_hex(seed.as_bytes()),
            name: name.to_owned(),
            started: now(),
        };
        v.say(build, None, "");
        v
    }
    fn say(&self, build: &Build, completed: Option<Pb>, error: &str) {
        let mut vertex = Pb::default()
            .string(1, &self.digest)
            .string(3, &self.name)
            .message(5, &self.started);
        if let Some(at) = completed {
            vertex = vertex.message(6, &at);
        }
        let msg = Pb::default().message(1, &vertex.string(7, error));
        build.update(|p| p.status.push(msg.0));
    }
    fn log(&self, build: &Build, stream: u64, line: &[u8]) {
        let log = Pb::default()
            .string(1, &self.digest)
            .message(2, &now())
            .uint(3, stream)
            .bytes(4, line);
        let msg = Pb::default().message(3, &log);
        build.update(|p| p.status.push(msg.0));
    }
    fn done(self, build: &Build, error: &str) {
        self.say(build, Some(now()), error);
    }
}

// --- the session: asking the client for its files ----------------------------

const STAT: u64 = 0;
const REQ: u64 = 1;
const DATA: u64 = 2;
const FIN: u64 = 3;
const ERR: u64 = 4;

/// Go's `os.FileMode` bits that say a file is not a regular one.
const MODE_DIR: u64 = 1 << 31;
const MODE_SYMLINK: u64 = 1 << 27;
const MODE_TYPE: u64 = MODE_DIR | MODE_SYMLINK | 1 << 26 | 1 << 25 | 1 << 24 | 1 << 21 | 1 << 19;

/// A context that is a Git repository: `https://host/repo.git#ref:dir`,
/// where the reference and the directory are both optional.
struct GitContext {
    url: String,
    reference: String,
    subdir: String,
}

impl GitContext {
    /// `None` for anything that is not plainly a repository to fetch
    /// over the network - which leaves out, on purpose, every spelling
    /// by which `git` can be made to run a command or read a local path.
    fn parse(context: &str) -> Option<Self> {
        let (url, fragment) = context.split_once('#').unwrap_or((context, ""));
        let (reference, subdir) = fragment.split_once(':').unwrap_or((fragment, ""));
        let remote = ["https://", "http://", "git://", "ssh://"]
            .iter()
            .any(|scheme| url.starts_with(scheme));
        let is_repository = url.ends_with(".git") || url.starts_with("git://");
        let plain = |s: &str| !s.starts_with('-') && !s.contains(['\n', '\0']);
        let inside = subdir.is_empty()
            || Path::new(subdir)
                .components()
                .all(|c| matches!(c, Component::Normal(_)));
        (remote && is_repository && plain(url) && plain(reference) && inside).then(|| Self {
            url: url.to_owned(),
            reference: reference.to_owned(),
            subdir: subdir.to_owned(),
        })
    }

    /// Clone it under `dest` with the host's `git`, and say where the
    /// context is. Its history is not part of a context, and goes.
    fn clone_into(&self, dest: &Path, mut log: impl FnMut(&[u8])) -> Result<PathBuf, String> {
        use std::process::{Command, Stdio};
        let repo = dest.join("repo");
        let git = |args: &[&str], log: &mut dyn FnMut(&[u8])| -> Result<bool, String> {
            let out = Command::new("git")
                .args(args)
                // Never a prompt: there is nobody at this end to answer.
                .env("GIT_TERMINAL_PROMPT", "0")
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("a Git context needs `git` on this machine: {e}"))?;
            for line in out.stderr.split_inclusive(|b| *b == b'\n') {
                log(line);
            }
            Ok(out.status.success())
        };
        let path = repo.to_string_lossy().into_owned();
        // A branch or a tag can be fetched alone. A commit cannot be
        // named to `clone`, so that takes everything and checks it out.
        let shallow: Vec<&str> = match self.reference.as_str() {
            "" => vec!["clone", "--depth", "1", "--", &self.url, &path],
            r => vec![
                "clone", "--depth", "1", "--branch", r, "--", &self.url, &path,
            ],
        };
        if !git(&shallow, &mut log)? {
            let _ = std::fs::remove_dir_all(&repo);
            let whole = git(&["clone", "--", &self.url, &path], &mut log)?
                && (self.reference.is_empty()
                    || git(
                        &["-C", &path, "checkout", "--detach", &self.reference],
                        &mut log,
                    )?);
            if !whole {
                return Err(format!("could not fetch {}", self.url));
            }
        }
        let _ = std::fs::remove_dir_all(repo.join(".git"));
        let context = match self.subdir.as_str() {
            "" => repo,
            dir => repo.join(dir),
        };
        match context.is_dir() {
            true => Ok(context),
            false => Err(format!("{} has no directory {:?}", self.url, self.subdir)),
        }
    }
}

/// Fetch a context the client holds as one archive, and unpack it
/// into `dest`: what `docker build - < context.tar` offers. The client
/// sends the archive's bytes as they are; `tar` is given them the same
/// way, and keeps every member inside the directory.
fn pull_archive(session: &h2::Client, id: &str, dest: &Path) -> io::Result<u64> {
    use std::process::{Command, Stdio};
    let path = format!("/{id}");
    let mut call = session.call(
        "/moby.upload.v1.Upload/Pull",
        &[("urlhost", "buildkit-session"), ("urlpath", &path)],
    )?;
    let mut tar: Option<std::process::Child> = None;
    let mut total = 0u64;
    while let Some(msg) = call.recv_message()? {
        let data = fields(&msg)
            .and_then(|f| {
                f.iter().find_map(|(n, v)| match (n, v) {
                    (1, Field::Bytes(d)) => Some(d.to_vec()),
                    _ => None,
                })
            })
            .unwrap_or_default();
        if data.is_empty() {
            continue;
        }
        if tar.is_none() {
            // Read from a pipe, `tar` cannot look ahead to see whether
            // it was handed gzip; the first bytes say.
            let unzip: &[&str] = match data.starts_with(&[0x1f, 0x8b]) {
                true => &["-z"],
                false => &[],
            };
            tar = Some(
                Command::new("tar")
                    .arg("-x")
                    .args(unzip)
                    .arg("-C")
                    .arg(dest)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .spawn()?,
            );
        }
        if let Some(stdin) = tar.as_mut().and_then(|t| t.stdin.as_mut()) {
            stdin.write_all(&data)?;
        }
        total += data.len() as u64;
    }
    if !call.status().is_some_and(|(code, _)| code == 0) {
        return Err(io::Error::other("the client did not send the archive"));
    }
    let Some(mut tar) = tar else {
        return Err(io::Error::other("the archive is empty"));
    };
    drop(tar.stdin.take());
    let out = tar.wait_with_output()?;
    if !out.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ));
    }
    Ok(total)
}

/// Ask the client for a secret by its id. `None` if it has none by
/// that name, which is not an error: a mount may say `required=false`.
fn secret(session: &h2::Client, id: &str) -> io::Result<Option<Vec<u8>>> {
    let mut call = session.call("/moby.buildkit.secrets.v1.Secrets/GetSecret", &[])?;
    call.send_message(&Pb::default().string(1, id).0)?;
    call.close_send()?;
    let mut data = None;
    while let Some(msg) = call.recv_message()? {
        data = Some(
            fields(&msg)
                .and_then(|f| {
                    f.iter().find_map(|(n, v)| match (n, v) {
                        (1, Field::Bytes(d)) => Some(d.to_vec()),
                        _ => None,
                    })
                })
                .unwrap_or_default(),
        );
    }
    Ok(data.filter(|_| call.status().is_some_and(|(code, _)| code == 0)))
}

/// Whether the client has an SSH agent to lend under the default id.
fn has_agent(session: &h2::Client) -> bool {
    let asked = session
        .call("/moby.sshforward.v1.SSH/CheckAgent", &[])
        .and_then(|mut call| {
            call.send_message(&[])?;
            call.close_send()?;
            while call.recv_message()?.is_some() {}
            Ok(call.status())
        });
    matches!(asked, Ok(Some((0, _))))
}

/// Carry one connection to the agent socket: what the build step
/// writes goes to the client's agent as messages, and what the agent
/// answers comes back, until either side is done.
fn forward_agent(conn: std::os::unix::net::UnixStream, session: &h2::Client) -> io::Result<()> {
    use std::io::Read;
    let mut call = session.call(
        "/moby.sshforward.v1.SSH/ForwardAgent",
        &[("buildkit.ssh.id", "default")],
    )?;
    let sending = call.sending();
    let mut from_step = conn.try_clone()?;
    let up = std::thread::spawn(move || {
        let mut buf = vec![0u8; 32 * 1024];
        while let Ok(n) = from_step.read(&mut buf) {
            if n == 0
                || sending
                    .message(&Pb::default().bytes(1, &buf[..n]).0)
                    .is_err()
            {
                break;
            }
        }
        let _ = sending.close();
    });
    let mut to_step = conn;
    while let Some(msg) = call.recv_message()? {
        let data = fields(&msg).and_then(|f| {
            f.iter().find_map(|(n, v)| match (n, v) {
                (1, Field::Bytes(d)) => Some(d.to_vec()),
                _ => None,
            })
        });
        if to_step.write_all(&data.unwrap_or_default()).is_err() {
            break;
        }
    }
    // Ends the thread above, if the step has not hung up already.
    let _ = to_step.shutdown(std::net::Shutdown::Both);
    let _ = up.join();
    Ok(())
}

/// A socket a build step can use as its SSH agent, for as long as this
/// lives: every connection to it is carried to the client's own.
struct Agent {
    path: PathBuf,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl Agent {
    fn lend(dir: &Path, session: &Arc<h2::Client>) -> io::Result<Self> {
        use std::sync::atomic::Ordering;
        let path = dir.join("agent.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path)?;
        // So the loop can look up from waiting and see it is over.
        listener.set_nonblocking(true)?;
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (stopped, session) = (Arc::clone(&stop), Arc::clone(session));
        std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((conn, _)) => {
                        let session = Arc::clone(&session);
                        std::thread::spawn(move || {
                            let _ = conn.set_nonblocking(false);
                            let _ = forward_agent(conn, &session);
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        Ok(Self { path, stop })
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The ids of the secrets a Dockerfile's steps mount, and whether any
/// step asks for an SSH agent. Read from the text, because which
/// secrets a build wants is only written there: the client offers
/// them one at a time to whoever asks by name.
fn mounts_asked_for(dockerfile: &str) -> (Vec<String>, bool) {
    let (mut ids, mut ssh) = (Vec::new(), false);
    for word in dockerfile.split_whitespace() {
        let Some(spec) = word.strip_prefix("--mount=") else {
            continue;
        };
        let parts: Vec<&str> = spec.split(',').collect();
        ssh |= parts.contains(&"type=ssh");
        if !parts.contains(&"type=secret") {
            continue;
        }
        let key = |k: &str| parts.iter().find_map(|p| p.strip_prefix(k));
        // No id: the file's name where it is to appear, as BuildKit has it.
        let id = key("id=").or_else(|| {
            key("target=")
                .or(key("dst="))
                .and_then(|t| t.rsplit('/').next())
        });
        if let Some(id) = id.filter(|i| !i.is_empty())
            && !ids.iter().any(|known| known == id)
        {
            ids.push(id.to_owned());
        }
    }
    (ids, ssh)
}

/// A name the client gave for a file, as a path under `root` and
/// nowhere else.
fn under(root: &Path, name: &str) -> io::Result<PathBuf> {
    let p = Path::new(name);
    if name.is_empty() || !p.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(io::Error::other(format!(
            "{name:?} is not a path inside the build context"
        )));
    }
    Ok(root.join(p))
}

/// Fetch one of the directories a client offers - `context`, or
/// `dockerfile` - into `dest`. This is the receiving half of fsutil's
/// protocol: the sender walks the directory and describes every entry,
/// then sends the contents of each file that is asked for by number.
fn fetch(session: &h2::Client, dir: &str, only: Option<&str>, dest: &Path) -> io::Result<u64> {
    use std::os::unix::fs::PermissionsExt;
    let mut meta = vec![("dir-name", dir)];
    if let Some(name) = only {
        meta.push(("followpaths", name));
    }
    let mut call = session.call("/moby.filesync.v1.FileSync/DiffCopy", &meta)?;
    let gone = || io::Error::other("the client stopped sending the build context");
    // The walk: one STAT an entry, numbered in the order they come,
    // and an empty one to say that is all.
    let mut files: Vec<(u64, PathBuf, u32)> = Vec::new();
    let mut id = 0u64;
    loop {
        let msg = call.recv_message()?.ok_or_else(gone)?;
        let packet = fields(&msg).ok_or_else(gone)?;
        let kind = packet
            .iter()
            .find_map(|(f, v)| match (f, v) {
                (1, Field::Int(k)) => Some(*k),
                _ => None,
            })
            .unwrap_or(STAT);
        if kind == ERR {
            return Err(io::Error::other(string_of(&packet, 4)));
        }
        if kind != STAT {
            return Err(gone());
        }
        let Some(stat) = packet.iter().find_map(|(f, v)| match (f, v) {
            (2, Field::Bytes(s)) => fields(s),
            _ => None,
        }) else {
            break;
        };
        let int = |field: u32| {
            stat.iter()
                .find_map(|(f, v)| match (f, v) {
                    (f, Field::Int(n)) if *f == field => Some(*n),
                    _ => None,
                })
                .unwrap_or(0)
        };
        let path = under(dest, &string_of(&stat, 1))?;
        let mode = int(2);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if mode & MODE_DIR != 0 {
            std::fs::create_dir_all(&path)?;
        } else if mode & MODE_SYMLINK != 0 {
            // Kept as written: the builder resolves a context's links
            // inside the context, as it does for any context.
            let _ = std::fs::remove_file(&path);
            std::os::unix::fs::symlink(string_of(&stat, 7), &path)?;
        } else if mode & MODE_TYPE == 0 {
            files.push((id, path, (mode & 0o777) as u32));
        }
        id += 1;
    }
    // The contents, one file at a time: asked for, written as it
    // arrives, ended by a DATA with nothing in it.
    let mut total = 0u64;
    for (id, path, mode) in files {
        call.send_message(&Pb::default().uint(1, REQ).uint(3, id).0)?;
        let mut out = std::fs::File::create(&path)?;
        loop {
            let msg = call.recv_message()?.ok_or_else(gone)?;
            let packet = fields(&msg).ok_or_else(gone)?;
            match packet.first() {
                Some((1, Field::Int(DATA))) => {}
                Some((1, Field::Int(ERR))) => return Err(io::Error::other(string_of(&packet, 4))),
                _ => return Err(gone()),
            }
            let data = packet.iter().find_map(|(f, v)| match (f, v) {
                (4, Field::Bytes(d)) => Some(*d),
                _ => None,
            });
            match data.filter(|d| !d.is_empty()) {
                Some(d) => {
                    out.write_all(d)?;
                    total += d.len() as u64;
                }
                None => break,
            }
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode | 0o600))?;
    }
    call.send_message(&Pb::default().uint(1, FIN).0)?;
    // The sender's own FIN, and then the end of the call.
    while call.recv_message()?.is_some() {}
    let _ = call.close_send();
    Ok(total)
}

// --- the build ---------------------------------------------------------------

/// What the server needs to run its own builder.
#[derive(Clone)]
pub(crate) struct Engine {
    pub exe: PathBuf,
    pub root_arg: Option<String>,
}

/// Run the Dockerfile frontend for a build: fetch what the client has,
/// build it, and say how it went. `Err` is a message for the client.
fn run_frontend(
    engine: &Engine,
    build: &Build,
    reference: &str,
    options: &[(String, String)],
) -> Result<Vec<(String, String)>, String> {
    let option = |k: &str| {
        options
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    };
    // What this builder cannot do is said, not half-done.
    // A context is a local directory, fetched a file at a time, unless
    // it is named - and the one name understood is the client's own
    // for an archive it holds, as `docker build - < context.tar` sends.
    let named = option("context").filter(|c| !c.is_empty());
    let archive = named.and_then(|url| url.strip_prefix("http://buildkit-session/"));
    let repository = match named {
        Some(url) if archive.is_none() => Some(GitContext::parse(url).ok_or_else(|| {
            format!(
                "rustainer's builder takes a directory, a tar archive or a Git repository \
                 as its context through BuildKit's protocol, not {url}; download it first"
            )
        })?),
        _ => None,
    };
    // Asked for and not done is said, not skipped: a step that needed
    // the host name or the memory would fail for no reason given.
    for (key, flag) in [
        ("add-hosts", "--add-host"),
        ("shm-size", "--shm-size"),
        ("ulimit", "--ulimit"),
    ] {
        if option(key).is_some_and(|v| !v.is_empty()) {
            return Err(format!("rustainer's builder does not implement {flag}"));
        }
    }
    // One platform a build: this machine's unless another is named.
    let platform = option("platform").filter(|p| !p.is_empty());
    if platform.is_some_and(|p| p.contains(',')) {
        return Err(
            "rustainer's builder builds for one platform at a time; build each and push them"
                .into(),
        );
    }
    let asked = build
        .wait(Duration::from_secs(30), |p| p.asked.clone())
        .ok_or("the build was never started")?;
    let session = (0..100)
        .find_map(|_| {
            let found = sessions()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&asked.session)
                .cloned();
            if found.is_none() {
                std::thread::sleep(Duration::from_millis(50));
            }
            found
        })
        .ok_or("the client offered no session to read the build context from")?;

    let mut random = [0u8; 8];
    let _ = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| io::Read::read_exact(&mut f, &mut random));
    let scratch = std::env::temp_dir().join(format!(
        "rustainer-buildkit-{}",
        random
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    ));
    // Removed however this function is left.
    struct Gone(PathBuf);
    impl Drop for Gone {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _gone = Gone(scratch.clone());
    let (dockerfiles, context) = (scratch.join("dockerfile"), scratch.join("context"));
    for d in [&dockerfiles, &context] {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }

    let filename = option("filename")
        .filter(|f| !f.is_empty())
        .unwrap_or("Dockerfile");
    let done = |v: Vertex, got: &io::Result<u64>| {
        let why = got.as_ref().err().map(ToString::to_string);
        v.done(build, why.as_deref().unwrap_or(""));
    };
    // An archive holds its own Dockerfile; a directory's is asked for
    // on its own, since `-f` may name one outside the context.
    let mut context = context;
    let dockerfile = match (archive, &repository) {
        (Some(id), _) => {
            let v = Vertex::start(build, "[internal] load build context");
            let got = pull_archive(&session, id, &context);
            done(v, &got);
            got.map_err(|e| format!("reading the build context: {e}"))?;
            under(&context, filename)
        }
        (None, Some(repo)) => {
            let v = Vertex::start(build, &format!("[internal] load git source {}", repo.url));
            let got = repo.clone_into(&context, |line| v.log(build, 2, line));
            v.say(
                build,
                Some(now()),
                got.as_ref().err().map_or("", String::as_str),
            );
            // The context is the directory the reference named, if it
            // named one, and the Dockerfile is looked for in there.
            context = got?;
            under(&context, filename)
        }
        (None, None) => {
            let v = Vertex::start(
                build,
                &format!("[internal] load build definition from {filename}"),
            );
            let got = fetch(&session, "dockerfile", Some(filename), &dockerfiles);
            done(v, &got);
            got.map_err(|e| format!("reading the Dockerfile: {e}"))?;
            under(&dockerfiles, filename)
        }
    }
    .map_err(|e| e.to_string())?;
    if !dockerfile.is_file() {
        return Err(format!(
            "failed to read dockerfile: open {filename}: no such file or directory"
        ));
    }

    // What the Dockerfile's steps will want mounted.
    let text = std::fs::read_to_string(&dockerfile).unwrap_or_default();
    let (wanted, ssh) = mounts_asked_for(&text);
    // An agent is lent where a step asks for one and the client has
    // one to lend. Where it has none the step runs without, as it
    // would in BuildKit: a mount is only an error if it says `required`.
    let agent = match ssh && has_agent(&session) {
        true => Some(
            Agent::lend(&scratch, &session).map_err(|e| format!("lending the SSH agent: {e}"))?,
        ),
        false => None,
    };
    let mut secrets: Vec<(String, PathBuf)> = Vec::new();
    for (n, id) in wanted.iter().enumerate() {
        // An id goes into a `--secret id=...,src=...` word.
        if id.contains([',', '=']) {
            continue;
        }
        if let Some(data) =
            secret(&session, id).map_err(|e| format!("asking for secret {id}: {e}"))?
        {
            use std::os::unix::fs::OpenOptionsExt;
            let path = scratch.join(format!("secret-{n}"));
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .and_then(|mut f| f.write_all(&data))
                .map_err(|e| e.to_string())?;
            secrets.push((id.clone(), path));
        }
    }
    // A cache to start from, where the client named a registry.
    let mut cache_from = option("cache-from")
        .and_then(|c| c.split(',').next())
        .filter(|c| !c.is_empty())
        .map(str::to_owned);
    if let Some(imports) = option("cache-imports").filter(|i| !i.is_empty()) {
        let imports: serde_json::Value = serde_json::from_str(imports).unwrap_or_default();
        for import in imports.as_array().into_iter().flatten() {
            match (import["Type"].as_str(), import["Attrs"]["ref"].as_str()) {
                (Some("registry"), Some(reference)) => {
                    cache_from.get_or_insert_with(|| reference.to_owned());
                }
                (kind, _) => {
                    return Err(format!(
                        "rustainer's builder imports a build cache from a registry, not from {:?}",
                        kind.unwrap_or("")
                    ));
                }
            }
        }
    }

    if archive.is_none() && repository.is_none() {
        let v = Vertex::start(build, "[internal] load build context");
        let got = fetch(&session, "context", None, &context);
        done(v, &got);
        got.map_err(|e| format!("reading the build context: {e}"))?;
    }

    // Named contexts: `--build-context name=...`. A directory of the
    // client's is fetched as the main one is, under its own name; an
    // image is passed on as the image it is.
    let mut named: Vec<(String, String)> = Vec::new();
    for (key, value) in options {
        let Some(name) = key.strip_prefix("context:") else {
            continue;
        };
        if name.is_empty() || name.contains(['=', '/']) || name.starts_with('.') {
            return Err(format!("{name:?} is not a name for a build context"));
        }
        if let Some(dir) = value.strip_prefix("local:") {
            let dest = scratch.join(format!("named-{}", named.len()));
            std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
            let v = Vertex::start(build, &format!("[internal] load build context {name}"));
            let got = fetch(&session, dir, None, &dest);
            done(v, &got);
            got.map_err(|e| format!("reading the build context {name}: {e}"))?;
            named.push((name.to_owned(), dest.to_string_lossy().into_owned()));
        } else if value.starts_with("docker-image://") {
            named.push((name.to_owned(), value.clone()));
        } else {
            return Err(format!(
                "rustainer's builder takes a directory or an image as the build context {name}, not {value}"
            ));
        }
    }

    // No name asked for: the image still has to be findable afterwards.
    let name = match asked.name.split(',').next().filter(|n| !n.is_empty()) {
        Some(n) => n.to_owned(),
        None => format!("buildx-{}:latest", reference.to_ascii_lowercase()),
    };
    let mut cmd = std::process::Command::new(&engine.exe);
    if let Some(root) = &engine.root_arg {
        cmd.arg("--root").arg(root);
    }
    cmd.arg("build")
        .arg("-t")
        .arg(&name)
        .arg("-f")
        .arg(&dockerfile);
    for (k, v) in options {
        if let Some(arg) = k.strip_prefix("build-arg:") {
            cmd.arg("--build-arg").arg(format!("{arg}={v}"));
        }
        if let Some(label) = k.strip_prefix("label:") {
            cmd.arg("--label").arg(format!("{label}={v}"));
        }
    }
    if let Some(t) = option("target").filter(|t| !t.is_empty()) {
        cmd.arg("--target").arg(t);
    }
    if option("no-cache").is_some() {
        cmd.arg("--no-cache");
    }
    if let Some(n) = option("force-network-mode").filter(|n| !n.is_empty()) {
        cmd.arg("--network").arg(n);
    }
    for (id, path) in &secrets {
        cmd.arg("--secret")
            .arg(format!("id={id},src={}", path.display()));
    }
    if let Some(reference) = &cache_from {
        cmd.arg("--cache-from").arg(reference);
    }
    if let Some(p) = platform {
        cmd.arg("--platform").arg(p);
    }
    for (name, value) in &named {
        cmd.arg("--build-context").arg(format!("{name}={value}"));
    }
    if let Some(agent) = &agent {
        cmd.arg("--ssh")
            .arg("default")
            .env("SSH_AUTH_SOCK", &agent.path);
    }
    cmd.arg(&context);

    let mut v = Vertex::start(build, &format!("[rustainer] build {name}"));
    // One pipe for both outputs, so the lines keep their order.
    let (reader, writer) = io::pipe().map_err(|e| e.to_string())?;
    let spawned = writer.try_clone().and_then(|err| {
        cmd.stdin(std::process::Stdio::null())
            .stdout(writer)
            .stderr(err)
            .spawn()
    });
    // This process's copies of the writing end, or the reading never ends.
    drop(cmd);
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            v.done(build, &e.to_string());
            return Err(format!("starting the builder: {e}"));
        }
    };
    let mut last = String::new();
    let mut lines = io::BufReader::new(reader);
    let mut line = Vec::new();
    while lines.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        let said = String::from_utf8_lossy(&line).trim().to_owned();
        // The builder announces each instruction as `[3/7] RUN ...`.
        // That is a step, and the client draws a step as a line of its
        // own with what follows as its output.
        if is_step(&said) {
            std::mem::replace(&mut v, Vertex::start(build, &said)).done(build, "");
        } else {
            v.log(build, 1, &line);
        }
        if !said.is_empty() {
            last = said;
        }
        line.clear();
    }
    let ok = child.wait().is_ok_and(|s| s.success());
    if !ok {
        v.done(build, &last);
        return Err(last);
    }
    v.done(build, "");
    let store =
        rustainer_image::Store::new(rustainer_image::Store::default_root()).platform(platform);
    // Every other name it was asked to have: `-t` given twice, or a
    // Compose file's `tags`. The names arrive as one list.
    for other in asked.name.split(',').skip(1).filter(|n| !n.is_empty()) {
        store
            .tag(&name, other)
            .map_err(|e| format!("naming the image {other}: {e}"))?;
    }
    let digest = store.local(&name).map(|i| i.digest).unwrap_or_default();
    Ok(vec![
        ("containerimage.config.digest".to_owned(), digest.clone()),
        ("containerimage.digest".to_owned(), digest),
        ("image.name".to_owned(), name),
    ])
}

/// `[3/7] RUN make`: the builder saying which instruction it is on.
fn is_step(line: &str) -> bool {
    let Some((counter, rest)) = line.strip_prefix('[').and_then(|l| l.split_once("] ")) else {
        return false;
    };
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    !rest.is_empty()
        && counter
            .split_once('/')
            .is_some_and(|(n, of)| number(n) && number(of))
}

// --- the services --------------------------------------------------------------

fn worker() -> Pb {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    Pb::default()
        .string(1, "rustainer")
        .message(3, &Pb::default().string(1, arch).string(2, "linux"))
        .message(5, &version())
}

fn version() -> Pb {
    Pb::default()
        .string(1, "github.com/MansurPro/rustainer")
        .string(2, env!("CARGO_PKG_VERSION"))
}

/// Answer with one message and a clean status.
fn reply(stream: &mut Stream, message: &Pb) -> io::Result<()> {
    stream.respond()?;
    stream.send_message(&message.0)?;
    stream.finish(0, "")
}

/// Answer with a status and nothing else.
fn refuse(stream: &mut Stream, status: u32, message: &str) -> io::Result<()> {
    let status = status.to_string();
    stream.send_headers(
        &[
            (":status", "200"),
            ("content-type", "application/grpc"),
            ("grpc-status", &status),
            ("grpc-message", message),
        ],
        true,
    )
}

const UNKNOWN: u32 = 2;
const NOT_FOUND: u32 = 5;
const UNIMPLEMENTED: u32 = 12;

fn call(engine: &Engine, headers: &Headers, stream: &mut Stream) -> io::Result<()> {
    let header = |name: &str| {
        headers
            .iter()
            .find(|(n, _)| n == name)
            .map_or("", |(_, v)| v.as_str())
    };
    let path = header(":path").to_owned();
    // Every method here takes one message.
    let request = stream.recv_message()?.unwrap_or_default();
    let Some(request) = fields(&request) else {
        return refuse(stream, UNKNOWN, "not a protobuf message");
    };
    match path.as_str() {
        "/moby.buildkit.v1.Control/ListWorkers" => {
            reply(stream, &Pb::default().message(1, &worker()))
        }
        "/moby.buildkit.v1.Control/Info" => reply(stream, &Pb::default().message(1, &version())),
        // A build here leaves layers in the image store and nothing
        // else: there is no separate cache to measure or to empty.
        "/moby.buildkit.v1.Control/DiskUsage" => reply(stream, &Pb::default()),
        "/moby.buildkit.v1.Control/Prune" => {
            stream.respond()?;
            stream.finish(0, "")
        }
        "/moby.buildkit.v1.Control/Status" => {
            let build = build_for(&string_of(&request, 1));
            stream.respond()?;
            let mut sent = 0;
            loop {
                let next = build.wait(BUILD_LIMIT, |p| {
                    let fresh: Vec<Vec<u8>> = p.status[sent..].to_vec();
                    (!fresh.is_empty() || p.finished).then_some((fresh, p.finished))
                });
                let Some((fresh, finished)) = next else {
                    break;
                };
                sent += fresh.len();
                for message in &fresh {
                    stream.send_message(message)?;
                }
                if finished && fresh.is_empty() {
                    break;
                }
            }
            stream.finish(0, "")
        }
        "/moby.buildkit.v1.Control/Solve" => {
            let reference = string_of(&request, 1);
            // What is to be done with the result. This builder makes
            // images and puts them in the store; a result to be written
            // out as files or an archive would be built, named after
            // nothing, and never written - so it is refused.
            let mut outputs = vec![string_of(&request, 3)];
            for (f, v) in &request {
                if let (13, Field::Bytes(exporter)) = (f, v)
                    && let Some(exporter) = fields(exporter)
                {
                    outputs.push(string_of(&exporter, 1));
                }
            }
            if let Some(kind) = outputs
                .iter()
                .find(|o| matches!(o.as_str(), "local" | "tar" | "oci"))
            {
                return refuse(
                    stream,
                    UNIMPLEMENTED,
                    &format!(
                        "rustainer's builder makes images: --output type={kind} is not \
                         implemented (build the image, then `docker save` or `docker cp`)"
                    ),
                );
            }
            let build = build_for(&reference);
            // The name is an attribute of the exporter: in the list of
            // exporters, or in the single one older clients send.
            let mut name = map_of(&request, 4)
                .into_iter()
                .find(|(k, _)| k == "name")
                .map(|(_, v)| v)
                .unwrap_or_default();
            for (f, v) in &request {
                if let (13, Field::Bytes(exporter)) = (f, v)
                    && let Some(exporter) = fields(exporter)
                    && let Some((_, n)) =
                        map_of(&exporter, 2).into_iter().find(|(k, _)| k == "name")
                {
                    name = n;
                }
            }
            build.update(|p| {
                p.asked = Some(Asked {
                    session: string_of(&request, 5),
                    name,
                });
            });
            // The client runs the frontend through `LLBBridge` and says
            // when it is done; a build that names a frontend here wants
            // it run without being asked again.
            let frontend = string_of(&request, 6);
            if !frontend.is_empty() {
                let built = match frontend.as_str() {
                    "dockerfile.v0" => {
                        run_frontend(engine, &build, &reference, &map_of(&request, 7))
                    }
                    other => Err(format!("rustainer's builder has no frontend {other:?}")),
                };
                build.update(|p| {
                    p.built = Some(built);
                    p.returned = true;
                });
            }
            let outcome = build.wait(BUILD_LIMIT, |p| {
                p.returned.then(|| match (p.built.take(), p.graph) {
                    // A graph was all there was, and nothing was built.
                    (None, true) => Some(Err(
                        "rustainer's builder runs Dockerfiles, not BuildKit build graphs"
                            .to_owned(),
                    )),
                    (built, _) => built,
                })
            });
            build.update(|p| p.finished = true);
            builds()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&reference);
            match outcome {
                Some(Some(Err(why))) => refuse(stream, UNKNOWN, &why),
                Some(done) => {
                    let mut answer = Pb::default();
                    for (k, v) in done.and_then(Result::ok).unwrap_or_default() {
                        answer = answer.entry(1, &k, &v);
                    }
                    reply(stream, &answer)
                }
                None => refuse(stream, UNKNOWN, "the build did not finish"),
            }
        }
        "/moby.buildkit.v1.frontend.LLBBridge/Ping" => {
            let mut pong = Pb::default();
            for (field, names) in [(1, buildkit_caps::FRONTEND), (2, buildkit_caps::LLB)] {
                for name in names {
                    pong = pong.message(field, &Pb::default().string(1, name).uint(2, 1));
                }
            }
            reply(stream, &pong.message(3, &worker()))
        }
        "/moby.buildkit.v1.frontend.LLBBridge/Solve" => {
            let reference = header("buildkit-controlapi-buildid").to_owned();
            let build = build_for(&reference);
            let frontend = string_of(&request, 2);
            if frontend.is_empty() {
                // A build graph. A newer buildx sends one before the
                // build, to look in a remote context for a policy file
                // beside the Dockerfile. This server solves no graphs;
                // it hands back a reference to nothing, every question
                // about which is answered "no such file". If a graph
                // turns out to be the whole build, `Solve` says so.
                build.update(|p| p.graph = true);
                return reply(
                    stream,
                    &Pb::default().message(
                        3,
                        &Pb::default().message(3, &Pb::default().string(1, "rustainer-graph")),
                    ),
                );
            }
            let built = match frontend.as_str() {
                "dockerfile.v0" => run_frontend(engine, &build, &reference, &map_of(&request, 3)),
                other => Err(format!("rustainer's builder has no frontend {other:?}")),
            };
            let failed = built.as_ref().err().cloned();
            build.update(|p| p.built = Some(built));
            match failed {
                Some(why) => refuse(stream, UNKNOWN, &why),
                // A result is a reference the client hands straight
                // back in `Return`; there is one, so one name will do.
                None => reply(
                    stream,
                    &Pb::default().message(
                        3,
                        &Pb::default().message(3, &Pb::default().string(1, "rustainer-result")),
                    ),
                ),
            }
        }
        "/moby.buildkit.v1.frontend.LLBBridge/StatFile"
        | "/moby.buildkit.v1.frontend.LLBBridge/ReadFile"
        | "/moby.buildkit.v1.frontend.LLBBridge/ReadDir" => {
            // Asked of the nothing a graph came to.
            refuse(
                stream,
                NOT_FOUND,
                &format!("{}: no such file or directory", string_of(&request, 2)),
            )
        }
        "/moby.buildkit.v1.frontend.LLBBridge/Return" => {
            let build = build_for(header("buildkit-controlapi-buildid"));
            // An error here is the client's own: its frontend call
            // failed, and it is passing that on.
            let theirs = request.iter().find_map(|(f, v)| match (f, v) {
                (2, Field::Bytes(status)) => fields(status).map(|s| string_of(&s, 2)),
                _ => None,
            });
            build.update(|p| {
                if let Some(why) = theirs.filter(|w| !w.is_empty())
                    && !matches!(p.built, Some(Err(_)))
                {
                    p.built = Some(Err(why));
                }
                p.returned = true;
            });
            reply(stream, &Pb::default())
        }
        other => refuse(
            stream,
            UNIMPLEMENTED,
            &format!("{other} is not implemented by rustainer's BuildKit API"),
        ),
    }
}

/// `POST /grpc`, after the 101: be BuildKit's control API on `stream`
/// until the client hangs up.
pub(crate) fn serve(stream: &TcpStream, engine: Engine) -> io::Result<()> {
    h2::serve(stream, move |headers, mut stream| {
        let _ = call(&engine, &headers, &mut stream);
    })
}

/// `POST /session`, after the 101: the client is now the server. Keep
/// its connection where a build can find it, for as long as it lasts.
pub(crate) fn session(stream: &TcpStream, id: &str) -> io::Result<()> {
    let client = Arc::new(h2::Client::start(stream)?);
    sessions()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.to_owned(), Arc::clone(&client));
    client.wait();
    sessions()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_written_is_the_message_read() {
        let m = Pb::default()
            .string(1, "ref")
            .uint(3, 300)
            .entry(7, "build-arg:WHO", "x")
            .entry(7, "filename", "Dockerfile")
            .message(13, &Pb::default().string(1, "moby").entry(2, "name", "a:1"));
        let f = fields(&m.0).unwrap();
        assert_eq!(string_of(&f, 1), "ref");
        assert!(matches!(f[1], (3, Field::Int(300))));
        assert_eq!(
            map_of(&f, 7),
            [
                ("build-arg:WHO".to_owned(), "x".to_owned()),
                ("filename".to_owned(), "Dockerfile".to_owned())
            ]
        );
        // Truncated, or with a length that runs off the end: not a message.
        assert!(fields(&m.0[..m.0.len() - 1]).is_none());
        assert!(fields(&[0x0a, 0x7f, 0x01]).is_none());
        assert!(fields(&[]).unwrap().is_empty());
    }

    #[test]
    fn a_dockerfile_says_which_secrets_it_wants() {
        let (ids, ssh) = mounts_asked_for(
            "FROM x\nRUN --mount=type=secret,id=npm cat /run/secrets/npm\n\
             RUN --mount=type=cache,target=/c --mount=type=secret,target=/etc/token,required=false true\n\
             RUN --mount=type=secret,id=npm again\n",
        );
        assert_eq!(ids, ["npm", "token"]);
        assert!(!ssh);
        assert!(mounts_asked_for("RUN --mount=type=ssh git clone x").1);
        assert!(
            mounts_asked_for("RUN echo --mount is just a word")
                .0
                .is_empty()
        );
    }

    #[test]
    fn a_step_reaches_the_clients_agent_through_the_session() {
        use std::io::Read;
        // The client's side of a session: it answers the agent call
        // by sending back what it was sent, in capitals.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let _ = h2::serve(&s, |headers, mut stream| {
                let has = |n: &str, v: &str| headers.iter().any(|(k, val)| k == n && val == v);
                assert!(has(":path", "/moby.sshforward.v1.SSH/ForwardAgent"));
                assert!(has("buildkit.ssh.id", "default"));
                stream.respond().unwrap();
                while let Some(m) = stream.recv_message().unwrap() {
                    let said = string_of(&fields(&m).unwrap(), 1).to_uppercase();
                    stream
                        .send_message(&Pb::default().string(1, &said).0)
                        .unwrap();
                }
                stream.finish(0, "").unwrap();
            });
        });
        let tcp = TcpStream::connect(addr).unwrap();
        let session = Arc::new(h2::Client::start(&tcp).unwrap());
        let dir = std::env::temp_dir().join(format!("rustainer-agent-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let agent = Agent::lend(&dir, &session).unwrap();
        // The build step's side: an ordinary client of an ordinary socket.
        let mut step = std::os::unix::net::UnixStream::connect(&agent.path).unwrap();
        step.write_all(b"sign this").unwrap();
        let mut back = [0u8; 9];
        step.read_exact(&mut back).unwrap();
        assert_eq!(&back, b"SIGN THIS");
        step.write_all(b"again").unwrap();
        let mut back = [0u8; 5];
        step.read_exact(&mut back).unwrap();
        assert_eq!(&back, b"AGAIN");
        drop(step);
        drop(agent);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_git_context_is_a_remote_repository_and_nothing_cleverer() {
        let g = GitContext::parse("https://example.com/a/b.git#v1.2:docker/app").unwrap();
        assert_eq!(
            (g.url.as_str(), g.reference.as_str(), g.subdir.as_str()),
            ("https://example.com/a/b.git", "v1.2", "docker/app")
        );
        let g = GitContext::parse("git://host/repo").unwrap();
        assert_eq!((g.reference.as_str(), g.subdir.as_str()), ("", ""));
        assert!(GitContext::parse("https://example.com/a/b.git#main").is_some());
        for refused in [
            // Not a repository, a local path, a transport that runs a command.
            "https://example.com/context.tar.gz",
            "/srv/repo.git",
            "file:///srv/repo.git",
            "ext::sh -c id.git",
            "--upload-pack=id.git",
            // A reference that is an option, a directory that climbs out.
            "https://example.com/a.git#--help",
            "https://example.com/a.git#main:../..",
            "https://example.com/a.git#main:/etc",
        ] {
            assert!(GitContext::parse(refused).is_none(), "{refused}");
        }
    }

    #[test]
    fn a_step_is_told_from_what_a_step_printed() {
        assert!(is_step("[1/5] FROM alpine:3.21"));
        assert!(is_step("[12/12] CMD cat /x"));
        for not in [
            "[1/5]",
            "[a/5] RUN x",
            "[1] RUN x",
            "output [1/5] here",
            "",
            "[/] x",
        ] {
            assert!(!is_step(not), "{not}");
        }
    }

    #[test]
    fn a_name_from_the_client_stays_inside_the_context() {
        let root = Path::new("/ctx");
        assert_eq!(under(root, "sub/file").unwrap(), Path::new("/ctx/sub/file"));
        for bad in ["", "/etc/passwd", "../x", "a/../../x", "./a"] {
            assert!(under(root, bad).is_err(), "{bad}");
        }
    }
}
