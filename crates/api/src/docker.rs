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
//! `version`, `info`, `ps`, `create`/`start`/`run`, `logs`, `attach`
//! (output only), `wait`, `stop`, `kill`, `restart`, `rm`, `inspect`,
//! `exec` (not interactive), `images`, `pull`, `rmi`, `image inspect`,
//! `network ls|create|inspect|rm`, `volume ls|create|inspect|rm`.
//!
//! # What is not, and is answered as such
//!
//! Anything else gets Docker's own error shape and a 501, naming the
//! request: builds through the API, events, interactive terminals, swarm. A client told plainly that a
//! call is not implemented fails where the problem is.
//!
//! # One difference of kind
//!
//! Docker has `create` and `start` as two steps, and this engine has
//! one. A created container is therefore a note on disk - the request,
//! kept - until it is started, at which point it becomes a `run`.

use std::io::{Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

use rustainer_core::state::{State, Status};
use rustainer_core::supervise::Config;
use rustainer_image::Store;
use serde_json::{Value, json};

use crate::{Server, http};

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
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        let first = parts.first().copied().unwrap_or("");
        let ours = [
            "_ping",
            "version",
            "info",
            "containers",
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
            ("GET", ["version"]) => ok(stream, 200, &self.docker_version()),
            ("GET", ["info"]) => ok(stream, 200, &self.docker_info()),
            ("GET", ["containers", "json"]) => {
                let all = truthy(req.param("all"));
                ok(stream, 200, &Value::Array(self.docker_ps(all)))
            }
            ("POST", ["containers", "create"]) => self.docker_create(stream, req),
            ("POST", ["containers", id, "start"]) => self.docker_start(stream, id),
            ("POST", ["containers", id, "stop"]) => {
                let t = req.param("t").unwrap_or_else(|| "10".into());
                self.docker_simple(stream, id, &["stop", "--time", &t, id])
            }
            ("POST", ["containers", id, "kill"]) => {
                self.docker_simple(stream, id, &["stop", "--time", "0", id])
            }
            ("POST", ["containers", id, "restart"]) => {
                self.docker_simple(stream, id, &["restart", id])
            }
            ("POST", ["containers", id, "wait"]) => self.docker_wait(stream, id),
            ("POST", ["containers", id, "attach"]) => self.docker_follow(stream, req, id, true),
            ("GET", ["containers", id, "logs"]) => {
                let follow = truthy(req.param("follow"));
                self.docker_follow(stream, req, id, follow)
            }
            ("GET", ["containers", id, "json"]) => match self.docker_inspect(id) {
                Some(v) => ok(stream, 200, &v),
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
                             "ContainerID": e["Container"] }),
                ),
                None => fail(stream, 404, &format!("No such exec instance: {id}")),
            },
            ("GET", ["images", "json"]) => ok(stream, 200, &Value::Array(self.docker_images())),
            ("POST", ["images", "create"]) => self.docker_pull(stream, req),
            ("GET", ["images", rest @ .., "json"]) if !rest.is_empty() => {
                let name = rest.join("/");
                match self.docker_image_inspect(&name) {
                    Some(v) => ok(stream, 200, &v),
                    None => fail(stream, 404, &format!("No such image: {name}")),
                }
            }
            ("DELETE", ["images", rest @ ..]) if !rest.is_empty() => {
                let name = rest.join("/");
                let (code, _, err) = self.capture(&["rmi", &name]);
                match code {
                    0 => ok(stream, 200, &json!([{ "Untagged": name }])),
                    _ => fail(stream, 404, &String::from_utf8_lossy(&err)),
                }
            }
            ("GET", ["networks"]) => ok(stream, 200, &Value::Array(self.docker_networks())),
            ("GET", ["networks", name]) => {
                match self
                    .docker_networks()
                    .into_iter()
                    .find(|n| n["Name"] == *name)
                {
                    Some(n) => ok(stream, 200, &n),
                    None => fail(stream, 404, &format!("network {name} not found")),
                }
            }
            ("POST", ["networks", "create"]) => {
                let spec: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                let Some(name) = spec["Name"].as_str().filter(|n| is_name(n)) else {
                    return Some(fail(stream, 400, "a network name is required"));
                };
                let mut args = vec!["network", "create", name];
                if let Some(subnet) = spec["IPAM"]["Config"][0]["Subnet"]
                    .as_str()
                    .filter(|s| is_name(s))
                {
                    args.extend(["--subnet", subnet]);
                }
                let (code, _, err) = self.capture(&args);
                let err = String::from_utf8_lossy(&err);
                match code {
                    0 => ok(stream, 201, &json!({ "Id": name, "Warning": "" })),
                    _ if err.contains("already exists") => fail(stream, 409, &err),
                    _ => fail(stream, 400, &err),
                }
            }
            ("DELETE", ["networks", name]) => {
                let (code, _, err) = self.capture(&["network", "rm", name]);
                let err = String::from_utf8_lossy(&err);
                match code {
                    0 => empty(stream, 204),
                    _ if err.contains("no network") => fail(stream, 404, &err),
                    // Still in use: Docker's 403 for the same refusal.
                    _ => fail(stream, 403, &err),
                }
            }
            ("GET", ["volumes"]) => ok(
                stream,
                200,
                &json!({ "Volumes": self.docker_volumes(), "Warnings": [] }),
            ),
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
                match find(self) {
                    Some(v) => ok(stream, 201, &v),
                    None => fail(stream, 500, &String::from_utf8_lossy(&err)),
                }
            }
            ("DELETE", ["volumes", name]) => {
                let (code, _, err) = self.capture(&["volume", "rm", name]);
                let err = String::from_utf8_lossy(&err);
                match code {
                    0 => empty(stream, 204),
                    _ if err.contains("no such volume") => fail(stream, 404, &err),
                    _ => fail(stream, 409, &err),
                }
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
        let mut cmd = std::process::Command::new(&self.exe);
        if let Some(root) = &self.root_arg {
            cmd.arg("--root").arg(root);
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
            "MemTotal": 0,
            "DockerRootDir": Store::default_root().display().to_string(),
            "Swarm": { "LocalNodeState": "inactive" },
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
            if !all && !running {
                continue;
            }
            let cfg = Config::load(&self.paths, id).ok();
            let note = self.read_note(id);
            let status = if running {
                "Up".to_owned()
            } else {
                // Killed by a signal is 128 plus the signal, as a shell
                // and Docker both report it.
                let code = st.exit_code.or(st.signal.map(|s| 128 + s)).unwrap_or(-1);
                format!("Exited ({code})")
            };
            out.push(json!({
                "Id": id,
                "Names": [format!("/{id}")],
                "Image": note.as_ref().and_then(|n| n["Image"].as_str()).unwrap_or(""),
                "ImageID": "",
                "Command": st.command.join(" "),
                "Created": st.created_at,
                "State": if running { "running" } else { "exited" },
                "Status": status,
                "Ports": cfg.as_ref().map(|c| c.ports.iter().map(|p| json!({
                    "IP": "0.0.0.0", "PrivatePort": p.container_port,
                    "PublicPort": p.host_port, "Type": "tcp",
                })).collect::<Vec<_>>()).unwrap_or_default(),
                "Labels": {},
                "Mounts": [],
                "NetworkSettings": { "Networks": {} },
            }));
        }
        if all {
            for (id, note) in self.created_only(&ids) {
                out.push(json!({
                    "Id": id, "Names": [format!("/{id}")], "Image": note["Image"],
                    "ImageID": "", "Command": "", "Created": note["CreatedAt"],
                    "State": "created", "Status": "Created", "Ports": [], "Labels": {},
                    "Mounts": [], "NetworkSettings": { "Networks": {} },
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
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        spec["CreatedAt"] = json!(now);
        std::fs::write(self.note_path(&id), spec.to_string())?;
        ok(stream, 201, &json!({ "Id": id, "Warnings": [] }))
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
        for b in strs(&host["Binds"]) {
            flag("-v", b);
        }
        for m in host["Mounts"].as_array().into_iter().flatten() {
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
        let mut command = strs(&spec["Cmd"]);
        let entry = strs(&spec["Entrypoint"]);
        if let Some((first, rest)) = entry.split_first() {
            flag("--entrypoint", first.clone());
            command.splice(0..0, rest.iter().cloned());
        }
        if host["Privileged"] == true {
            a.push("--privileged".into());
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
        let args = Self::run_args(id, &spec);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, _, err) = self.capture(&args);
        match code {
            0 => empty(stream, 204),
            _ => fail(stream, 500, &String::from_utf8_lossy(&err)),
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
        empty(stream, 204)
    }

    /// Say, when the container has exited, with what.
    ///
    /// In two parts, as Docker's does: the headers at once, the answer
    /// when there is one. A client that is about to start a container
    /// asks this first and does not go on until the headers arrive, so
    /// holding the whole response back until the exit means the
    /// container it is waiting on never starts.
    fn docker_wait(&self, stream: &mut TcpStream, id: &str) -> std::io::Result<()> {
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
                        let _ = self.capture(&["rm", "--force", id]);
                        let _ = std::fs::remove_file(self.note_path(id));
                    }
                    break json!({ "StatusCode": code });
                }
                Ok(_) => seen = true,
                // Removed while being waited on, or never started and
                // then deleted: there is no status to report.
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

    /// `logs`, `logs --follow` and `attach`: the container's two output
    /// files, as Docker's framed stream.
    fn docker_follow(
        &self,
        stream: &mut TcpStream,
        req: &http::Request,
        id: &str,
        follow: bool,
    ) -> std::io::Result<()> {
        if !self.paths.dir(id).exists() && !self.note_path(id).exists() {
            return fail(stream, 404, &format!("No such container: {id}"));
        }
        let head = if req.header("upgrade").is_some() {
            "HTTP/1.1 101 UPGRADED\r\nContent-Type: application/vnd.docker.multiplexed-stream\r\n\
             Connection: Upgrade\r\nUpgrade: tcp\r\n\r\n"
        } else {
            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.docker.multiplexed-stream\r\n\
             Connection: close\r\n\r\n"
        };
        stream.write_all(head.as_bytes())?;
        stream.flush()?;
        let files = [
            (1u8, self.paths.stdout_log(id)),
            (2u8, self.paths.stderr_log(id)),
        ];
        let mut at = [0u64; 2];
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            // Read the state BEFORE the files: an exit seen first and
            // output read second cannot miss the last lines.
            let done = !follow
                || match State::load(&self.paths, id) {
                    Ok(st) => st.observed_status() == Status::Exited,
                    // Not started yet (attach comes before start), or
                    // already removed.
                    Err(_) => !self.note_path(id).exists(),
                };
            let mut moved = false;
            for (i, (kind, path)) in files.iter().enumerate() {
                let Ok(mut f) = std::fs::File::open(path) else {
                    continue;
                };
                f.seek(SeekFrom::Start(at[i]))?;
                loop {
                    let n = f.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    frame(stream, *kind, &buf[..n])?;
                    at[i] += n as u64;
                    moved = true;
                }
            }
            stream.flush()?;
            if done && !moved {
                return Ok(());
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
        let status = match observed {
            None => "created",
            Some(_) if running => "running",
            Some(_) => "exited",
        };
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
        Some(json!({
            "Id": id,
            "Name": format!("/{id}"),
            "Created": rfc3339(created),
            "Path": command.first().cloned().unwrap_or_default(),
            "Args": command.iter().skip(1).collect::<Vec<_>>(),
            "Image": image,
            "State": {
                "Status": status,
                "Running": running,
                "Paused": false,
                "Restarting": false,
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
                "Env": note.as_ref().map(|n| n["Env"].clone()).unwrap_or(json!([])),
                "Hostname": st.as_ref().and_then(|s| s.hostname.clone()).unwrap_or_default(),
                "Tty": false,
                "Labels": {},
            },
            "HostConfig": note.as_ref().map(|n| n["HostConfig"].clone()).unwrap_or(json!({})),
            "NetworkSettings": {
                "IPAddress": ip,
                "Ports": {},
                "Networks": { "bridge": { "IPAddress": ip } },
            },
            "Mounts": [],
        }))
    }

    fn docker_exec_create(
        &self,
        stream: &mut TcpStream,
        req: &http::Request,
        id: &str,
    ) -> std::io::Result<()> {
        if !self.paths.dir(id).exists() {
            return fail(stream, 404, &format!("No such container: {id}"));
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

    /// Run the command and hand back what it printed.
    // ponytail: collected and sent when the command ends, not streamed,
    // and with no stdin. Wire it to the pty relay the page's terminal
    // already uses if `docker exec -it` is wanted through this door.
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
        let container = spec["Container"].as_str().unwrap_or("").to_owned();
        let mut args: Vec<String> = vec!["exec".into()];
        for e in spec["Env"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            args.extend(["-e".to_owned(), e.to_owned()]);
        }
        args.push(container);
        args.extend(
            spec["Cmd"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c.as_str().map(str::to_owned)),
        );
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, out, err) = self.capture(&args);
        spec["ExitCode"] = json!(code);
        std::fs::write(self.note_path(&name), spec.to_string())?;
        let head = if req.header("upgrade").is_some() {
            "HTTP/1.1 101 UPGRADED\r\nContent-Type: application/vnd.docker.multiplexed-stream\r\n\
             Connection: Upgrade\r\nUpgrade: tcp\r\n\r\n"
        } else {
            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.docker.multiplexed-stream\r\n\
             Connection: close\r\n\r\n"
        };
        stream.write_all(head.as_bytes())?;
        frame(stream, 1, &out)?;
        frame(stream, 2, &err)?;
        stream.flush()
    }

    /// The three built-in modes and every network that was created,
    /// read from where `network create` records them.
    fn docker_networks(&self) -> Vec<Value> {
        let shape = |name: &str, driver: &str, ipam: Value| {
            json!({
                "Name": name, "Id": name, "Created": rfc3339(0), "Scope": "local",
                "Driver": driver, "EnableIPv6": false, "Internal": false,
                "Attachable": false, "Ingress": false, "Containers": {}, "Options": {},
                "Labels": {}, "IPAM": { "Driver": "default", "Config": ipam },
            })
        };
        let mut out = vec![
            shape("bridge", "bridge", json!([])),
            shape("host", "host", json!([])),
            shape("none", "null", json!([])),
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
            let subnet = format!("{gw}/{}", n["prefix"]);
            made.push(shape(
                name,
                "bridge",
                json!([{ "Subnet": subnet, "Gateway": gw }]),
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
            out.push(json!({
                "Name": e.file_name().to_string_lossy(), "Driver": "local",
                "Mountpoint": e.path().display().to_string(), "CreatedAt": rfc3339(0),
                "Labels": {}, "Options": {}, "Scope": "local",
            }));
        }
        out.sort_by_key(|v| v["Name"].as_str().map(str::to_owned));
        out
    }

    fn docker_images(&self) -> Vec<Value> {
        self.images()
            .as_array()
            .into_iter()
            .flatten()
            .map(|i| {
                let name = i["name"].as_str().or(i["reference"].as_str()).unwrap_or("");
                json!({
                    "Id": i["digest"],
                    "RepoTags": [name],
                    "RepoDigests": [],
                    "Created": 0,
                    "Size": i["size"].as_u64().unwrap_or(0),
                    "SharedSize": -1,
                    "Containers": -1,
                    "Labels": {},
                })
            })
            .collect()
    }

    fn docker_image_inspect(&self, name: &str) -> Option<Value> {
        let image = Store::new(Store::default_root()).local(name)?;
        Some(json!({
            "Id": image.digest,
            "RepoTags": [name],
            "RepoDigests": [],
            "Os": "linux",
            "Architecture": arch(),
            "Config": {
                "Env": image.env, "Cmd": image.cmd, "Entrypoint": image.entrypoint,
                "WorkingDir": image.working_dir.unwrap_or_default(),
                "User": image.user.unwrap_or_default(),
            },
            "RootFS": { "Type": "layers", "Layers": image.diff_ids },
            "Size": 0,
        }))
    }

    fn docker_pull(&self, stream: &mut TcpStream, req: &http::Request) -> std::io::Result<()> {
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
        let (code, _, err) = self.capture(&["pull", &reference]);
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
    fn a_timestamp_is_written_the_way_docker_writes_one() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
    }
}
