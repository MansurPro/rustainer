//! Swarm mode, for a swarm of one.
//!
//! `docker swarm`, `docker service` and `docker stack` describe what
//! should be running and leave it to managers to make it so across a
//! cluster. This is the same API with this machine as the whole
//! cluster: one node, a manager, and services whose replicas are
//! containers of this engine. A service is a stored specification; a
//! task is a container named `<service>.<slot>.<task id>` that carries
//! Swarm's own labels, which is how a list of tasks is a list of
//! containers and nothing is kept in two places.
//!
//! Services are brought to what was asked for when something is asked
//! (create, update, scale, remove) and again every few seconds for as
//! long as the server runs, which is what replaces a task that has
//! gone. With the server stopped there is nobody to do that, and a
//! task that dies is still restarted by its own supervisor, which is
//! what a restart policy of `any` means.
// ponytail: one node. `swarm join`, overlay networks across machines,
// and raft are refused or absent, and a published port is a small
// proxy of this engine's own, taking TCP connections round-robin to
// the tasks. A second node is where each of those starts to mean
// something more.

use super::*;

const NOT_A_MANAGER: &str = "This node is not a swarm manager. Use \"docker swarm init\" or \
     \"docker swarm join\" to connect this node to swarm and try again.";

/// An id as Swarm makes them: twenty-five lower-case letters and digits.
fn swarm_id() -> String {
    let mut b = [0u8; 25];
    let _ = File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b));
    b.iter()
        .map(|x| char::from(b"abcdefghijklmnopqrstuvwxyz0123456789"[usize::from(*x) % 36]))
        .collect()
}

/// Held by whoever is changing what a service's tasks are.
fn changing() -> std::sync::MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(|e| e.into_inner())
}

fn now() -> u64 {
    rustainer_core::state::now()
}

/// The image a task runs. A client pins a tag to the digest a registry
/// gave for it (`alpine:3.21@sha256:...`); the tag is what this store
/// knows the image by.
fn task_image(image: &str) -> &str {
    match image.split_once('@') {
        Some((tagged, _)) if tagged.rsplit('/').next().is_some_and(|n| n.contains(':')) => tagged,
        _ => image,
    }
}

fn replicas(spec: &Value) -> u64 {
    // No number given, or `global`: one a node, and there is one node.
    spec["Mode"]["Replicated"]["Replicas"].as_u64().unwrap_or(1)
}

impl Server {
    fn swarm_dir(&self) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let dir = self.note_path("x").with_file_name("swarm");
        for sub in ["services", "secrets", "configs", "tasks", "mesh"] {
            let _ = std::fs::create_dir_all(dir.join(sub));
        }
        // Secrets are kept here as they were given. What keeps them is
        // this directory being its owner's alone.
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        dir
    }

    fn swarm(&self) -> Option<Value> {
        serde_json::from_slice(&std::fs::read(self.swarm_dir().join("swarm.json")).ok()?).ok()
    }

    fn node(&self, swarm: &Value) -> Value {
        let sys = self.system();
        let created = rfc3339(swarm["CreatedAt"].as_u64().unwrap_or(0));
        json!({
            "ID": swarm["NodeID"],
            "Version": { "Index": 1 },
            "CreatedAt": created, "UpdatedAt": created,
            "Spec": { "Labels": {}, "Role": "manager", "Availability": "active" },
            "Description": {
                "Hostname": sys["hostname"].as_str().unwrap_or("rustainer"),
                "Platform": { "Architecture": std::env::consts::ARCH, "OS": "linux" },
                "Resources": {
                    "NanoCPUs": std::thread::available_parallelism().map_or(1, |n| n.get()) as u64
                        * 1_000_000_000,
                    "MemoryBytes": 0,
                },
                "Engine": { "EngineVersion": env!("CARGO_PKG_VERSION"), "Plugins": [] },
            },
            "Status": { "State": "ready", "Addr": "127.0.0.1" },
            "ManagerStatus": { "Leader": true, "Reachability": "reachable", "Addr": "127.0.0.1:2377" },
        })
    }

    /// Keep the services as they were asked to be, for as long as this
    /// server runs: a task that has gone is replaced, and a published
    /// port whose proxy has gone gets another. Swarm's managers do this
    /// always; a server that is not running cannot, and the tasks' own
    /// restart policies are what is left then.
    pub(super) fn swarm_watch(&self) {
        // Looked for without being made: most servers never have one.
        let marker = self
            .note_path("x")
            .with_file_name("swarm")
            .join("swarm.json");
        loop {
            std::thread::sleep(Duration::from_secs(3));
            if !marker.exists() {
                continue;
            }
            for service in self.services() {
                let _ = self.reconcile(service["ID"].as_str().unwrap_or(""));
            }
        }
    }

    /// What `docker info` says of the swarm.
    pub(super) fn swarm_info(&self) -> Value {
        match self.swarm() {
            None => json!({ "LocalNodeState": "inactive" }),
            Some(s) => json!({
                "NodeID": s["NodeID"], "NodeAddr": "127.0.0.1",
                "LocalNodeState": "active", "ControlAvailable": true, "Error": "",
                "RemoteManagers": [{ "NodeID": s["NodeID"], "Addr": "127.0.0.1:2377" }],
                "Nodes": 1, "Managers": 1,
                "Cluster": { "ID": s["ID"] },
            }),
        }
    }

    fn services(&self) -> Vec<Value> {
        let mut out: Vec<Value> = std::fs::read_dir(self.swarm_dir().join("services"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
            .collect();
        out.sort_by_key(|s: &Value| s["Spec"]["Name"].as_str().map(str::to_owned));
        out
    }

    /// A service by its id, its name, or the start of its id.
    fn service(&self, token: &str) -> Option<Value> {
        let all = self.services();
        all.iter()
            .find(|s| s["ID"] == token || s["Spec"]["Name"] == token)
            .or_else(|| {
                let mut by_prefix = all.iter().filter(|s| {
                    !token.is_empty() && s["ID"].as_str().is_some_and(|i| i.starts_with(token))
                });
                let one = by_prefix.next()?;
                by_prefix.next().is_none().then_some(one)
            })
            .cloned()
    }

    fn save_service(&self, service: &Value) -> std::io::Result<()> {
        let id = service["ID"].as_str().unwrap_or("");
        std::fs::write(
            self.swarm_dir().join("services").join(format!("{id}.json")),
            service.to_string(),
        )
    }

    /// A service as a client is shown it.
    fn shown(&self, service: &Value, with_status: bool) -> Value {
        let mut s = json!({
            "ID": service["ID"], "Version": service["Version"],
            "CreatedAt": rfc3339(service["CreatedAt"].as_u64().unwrap_or(0)),
            "UpdatedAt": rfc3339(service["UpdatedAt"].as_u64().unwrap_or(0)),
            "Spec": service["Spec"],
            "Endpoint": {
                "Spec": service["Spec"]["EndpointSpec"],
                "Ports": service["Spec"]["EndpointSpec"]["Ports"],
            },
        });
        if service["PreviousSpec"].is_object() {
            s["PreviousSpec"] = service["PreviousSpec"].clone();
        }
        if with_status {
            let running = self
                .tasks_of(service)
                .iter()
                .filter(|t| t["Status"]["State"] == "running")
                .count();
            s["ServiceStatus"] = json!({
                "RunningTasks": running,
                "DesiredTasks": replicas(&service["Spec"]),
                "CompletedTasks": 0,
            });
        }
        s
    }

    /// The containers that are a service's tasks: `(slot, name, spec
    /// hash, running)` each.
    fn task_containers(&self, service_id: &str) -> Vec<(u64, String, String, bool)> {
        self.docker_ps(true)
            .into_iter()
            .filter(|c| c["Labels"]["com.docker.swarm.service.id"] == service_id)
            .map(|c| {
                let label = |k: &str| c["Labels"][k].as_str().unwrap_or("").to_owned();
                (
                    label("rustainer.swarm.slot").parse().unwrap_or(0),
                    c["Names"][0]
                        .as_str()
                        .unwrap_or("")
                        .trim_start_matches('/')
                        .to_owned(),
                    label("rustainer.swarm.spec"),
                    c["State"] == "running",
                )
            })
            .collect()
    }

    /// A service's tasks, as Swarm describes a task.
    fn tasks_of(&self, service: &Value) -> Vec<Value> {
        let id = service["ID"].as_str().unwrap_or("");
        let node = self
            .swarm()
            .map(|s| s["NodeID"].clone())
            .unwrap_or_default();
        let mut tasks: Vec<Value> = self
            .docker_ps(true)
            .into_iter()
            .filter(|c| c["Labels"]["com.docker.swarm.service.id"] == id)
            .map(|c| {
                let running = c["State"] == "running";
                let created = rfc3339(c["Created"].as_u64().unwrap_or(0));
                let state = match (running, c["State"].as_str()) {
                    (true, _) => "running",
                    (_, Some("created")) => "preparing",
                    // Stopped and still here: it failed, or was told to stop.
                    _ => "failed",
                };
                json!({
                    "ID": c["Labels"]["com.docker.swarm.task.id"],
                    "Version": { "Index": 1 },
                    "CreatedAt": created, "UpdatedAt": created,
                    "Labels": {},
                    "Spec": service["Spec"]["TaskTemplate"],
                    "ServiceID": id,
                    "Slot": c["Labels"]["rustainer.swarm.slot"].as_str().and_then(|s| s.parse::<u64>().ok()),
                    "NodeID": node,
                    "Status": {
                        "Timestamp": created, "State": state,
                        "Message": if running { "started" } else { "stopped" },
                        "ContainerStatus": { "ContainerID": c["Id"], "ExitCode": 0 },
                        "PortStatus": {},
                    },
                    "DesiredState": "running",
                })
            })
            .collect();
        tasks.sort_by_key(|t| t["Slot"].as_u64());
        tasks
    }

    fn remove_task(&self, name: &str) {
        let _ = self.capture(&["rm", "--force", name]);
        let _ = std::fs::remove_file(self.note_path(name));
        // And the copies of secrets and configs that were its own.
        if let Some(task) = name.rsplit('.').next() {
            let _ = std::fs::remove_dir_all(self.swarm_dir().join("tasks").join(task));
        }
    }

    /// Stop the proxy holding a published port, if it is one of ours.
    fn unpublish(&self, port: &str) {
        let mesh = self.swarm_dir().join("mesh");
        let pid = std::fs::read_to_string(mesh.join(format!("{port}.pid")))
            .ok()
            .and_then(|p| p.trim().parse::<i32>().ok());
        // A pid from a file is only a number until the process it names
        // is seen to be the one the file was written by.
        if let Some(pid) = pid
            && std::fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|c| String::from_utf8_lossy(&c).contains("mesh-proxy"))
            && let Some(p) = rustix::process::Pid::from_raw(pid)
        {
            let _ = rustix::process::kill_process(p, rustix::process::Signal::TERM);
        }
        for ext in ["pid", "tasks", "owner"] {
            let _ = std::fs::remove_file(mesh.join(format!("{port}.{ext}")));
        }
    }

    /// Stop every proxy a service holds, except the ports in `keep`.
    fn unpublish_all(&self, service_id: &str, keep: &[String]) {
        let mesh = self.swarm_dir().join("mesh");
        for e in std::fs::read_dir(&mesh).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some(port) = name.strip_suffix(".owner")
                && std::fs::read_to_string(e.path()).is_ok_and(|o| o == service_id)
                && !keep.iter().any(|k| k == port)
            {
                self.unpublish(port);
            }
        }
    }

    /// Publish a service's ports: for each, a proxy on the host port
    /// that hands connections to the service's running tasks in turn.
    /// The list of tasks is a file the proxy reads afresh, so this is
    /// also how it learns of a scale or an update.
    fn publish(&self, service: &Value) -> Result<(), String> {
        let sid = service["ID"].as_str().unwrap_or("");
        let mesh = self.swarm_dir().join("mesh");
        let ips: Vec<String> = self
            .task_containers(sid)
            .iter()
            .filter(|t| t.3)
            .filter_map(|t| Config::load(&self.paths, &t.1).ok()?.ip)
            .collect();
        let mut held = Vec::new();
        for p in service["Spec"]["EndpointSpec"]["Ports"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let (Some(target), Some(published)) =
                (p["TargetPort"].as_u64(), p["PublishedPort"].as_u64())
            else {
                continue;
            };
            if p["Protocol"].as_str().is_some_and(|proto| proto != "tcp") {
                return Err(format!(
                    "port {published}: rustainer publishes a service's TCP ports only"
                ));
            }
            let port = published.to_string();
            let owner =
                std::fs::read_to_string(mesh.join(format!("{port}.owner"))).unwrap_or_default();
            if !owner.is_empty() && owner != sid {
                return Err(format!(
                    "port {port} is already published by another service"
                ));
            }
            let tasks: String = ips.iter().map(|ip| format!("{ip}:{target}\n")).collect();
            std::fs::write(mesh.join(format!("{port}.tasks")), tasks).map_err(|e| e.to_string())?;
            held.push(port.clone());
            let ready = mesh.join(format!("{port}.pid"));
            // Still holding the port: the pid on record is a proxy.
            let alive = std::fs::read_to_string(&ready)
                .ok()
                .and_then(|p| std::fs::read(format!("/proc/{}/cmdline", p.trim())).ok())
                .is_some_and(|c| String::from_utf8_lossy(&c).contains("mesh-proxy"));
            if !owner.is_empty() && alive {
                continue;
            }
            let _ = std::fs::remove_file(&ready);
            use std::os::unix::process::CommandExt;
            let mut cmd = std::process::Command::new(&self.exe);
            if let Some(root) = &self.root_arg {
                cmd.arg("--root").arg(root);
            }
            let mut child = cmd
                .arg("mesh-proxy")
                .arg(&port)
                .arg(mesh.join(format!("{port}.tasks")))
                .arg(&ready)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                // A group of its own: it is to outlive this server.
                .process_group(0)
                .spawn()
                .map_err(|e| e.to_string())?;
            // It writes its pid when it has the port, or exits because
            // it could not get it.
            let got = (0..100).any(|_| {
                std::thread::sleep(Duration::from_millis(20));
                ready.exists() || child.try_wait().is_ok_and(|s| s.is_some())
            });
            if !got || !ready.exists() {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(mesh.join(format!("{port}.tasks")));
                return Err(format!("port {port} is already in use on this machine"));
            }
            std::fs::write(mesh.join(format!("{port}.owner")), sid).map_err(|e| e.to_string())?;
            // Reaped by whoever waits for it; this server need not.
            std::thread::spawn(move || drop(child.wait()));
        }
        self.unpublish_all(sid, &held);
        Ok(())
    }

    /// The stored secrets or configs (`kind` is which).
    fn objects(&self, kind: &str) -> Vec<Value> {
        let mut out: Vec<Value> = std::fs::read_dir(self.swarm_dir().join(kind))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
            .collect();
        out.sort_by_key(|o: &Value| o["Spec"]["Name"].as_str().map(str::to_owned));
        out
    }

    fn object(&self, kind: &str, token: &str) -> Option<Value> {
        self.objects(kind)
            .into_iter()
            .find(|o| o["ID"] == token || o["Spec"]["Name"] == token)
    }

    /// A secret or config as a client is shown it: a config with its
    /// data, a secret never.
    fn object_shown(kind: &str, o: &Value) -> Value {
        let mut spec = o["Spec"].clone();
        if kind == "secrets"
            && let Some(s) = spec.as_object_mut()
        {
            s.remove("Data");
        }
        json!({
            "ID": o["ID"], "Version": o["Version"],
            "CreatedAt": rfc3339(o["CreatedAt"].as_u64().unwrap_or(0)),
            "UpdatedAt": rfc3339(o["UpdatedAt"].as_u64().unwrap_or(0)),
            "Spec": spec,
        })
    }

    /// The services whose tasks are given a secret or config.
    fn users_of(&self, kind: &str, id: &str) -> Vec<String> {
        let (list, key) = match kind {
            "secrets" => ("Secrets", "SecretID"),
            _ => ("Configs", "ConfigID"),
        };
        self.services()
            .iter()
            .filter(|s| {
                s["Spec"]["TaskTemplate"]["ContainerSpec"][list]
                    .as_array()
                    .is_some_and(|l| l.iter().any(|r| r[key] == id))
            })
            .filter_map(|s| s["Spec"]["Name"].as_str().map(str::to_owned))
            .collect()
    }

    /// Give a task its secrets and configs: each written out for this
    /// task alone, with the owner and mode the service asked for, and
    /// bound into the container read-only. `Err` if one is not there.
    fn task_files(&self, c: &Value, task_id: &str) -> Result<Vec<Value>, String> {
        use std::os::unix::fs::PermissionsExt;
        let dir = self.swarm_dir().join("tasks").join(task_id);
        let mut binds = Vec::new();
        for (kind, list, key, base) in [
            ("secrets", "Secrets", "SecretID", "/run/secrets/"),
            ("configs", "Configs", "ConfigID", "/"),
        ] {
            for (n, wanted) in c[list].as_array().into_iter().flatten().enumerate() {
                let id = wanted[key].as_str().unwrap_or("");
                let stored = self
                    .object(kind, id)
                    .ok_or_else(|| format!("{} {id} not found", &kind[..kind.len() - 1]))?;
                let data = unbase64(stored["Spec"]["Data"].as_str().unwrap_or(""))
                    .ok_or_else(|| format!("{} {id} is not readable", &kind[..kind.len() - 1]))?;
                let file = &wanted["File"];
                let name = file["Name"].as_str().unwrap_or("");
                // A name, or a path of the service's choosing. Either
                // way it ends up a word in a `-v`, so no colons.
                let target = match name.starts_with('/') {
                    true => name.to_owned(),
                    false => format!("{base}{name}"),
                };
                if name.is_empty()
                    || target.contains([':', '\n'])
                    || target.split('/').any(|p| p == "..")
                {
                    return Err(format!("{name:?} is not somewhere a file can be put"));
                }
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let path = dir.join(format!("{kind}-{n}"));
                std::fs::write(&path, data).map_err(|e| e.to_string())?;
                let mode = file["Mode"].as_u64().map_or(0o444, |m| m as u32 & 0o777);
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode));
                let id_of = |k: &str| file[k].as_str().and_then(|v| v.parse::<u32>().ok());
                let _ = std::os::unix::fs::chown(&path, id_of("UID"), id_of("GID"));
                binds.push(json!(format!("{}:{target}:ro", path.display())));
            }
        }
        Ok(binds)
    }

    /// Start one task of a service in a slot. `Err` is why it did not.
    fn start_task(&self, service: &Value, slot: u64, hash: &str) -> Result<(), String> {
        let spec = &service["Spec"];
        let template = &spec["TaskTemplate"];
        let c = &template["ContainerSpec"];
        let (service_id, service_name) = (
            service["ID"].as_str().unwrap_or(""),
            spec["Name"].as_str().unwrap_or(""),
        );
        let image = task_image(c["Image"].as_str().unwrap_or(""));
        if !is_name(image) {
            return Err(format!("not a valid image: {image}"));
        }
        if Store::new(Store::default_root()).local(image).is_none() {
            let (code, _, err) = self.capture(&["pull", image]);
            if code != 0 {
                return Err(format!(
                    "pulling {image}: {}",
                    String::from_utf8_lossy(&err).trim()
                ));
            }
        }
        let task_id = swarm_id();
        let name = format!("{service_name}.{slot}.{task_id}");
        let mut labels = match c["Labels"].as_object() {
            Some(l) => l.clone(),
            None => serde_json::Map::new(),
        };
        let node = self
            .swarm()
            .map(|s| s["NodeID"].clone())
            .unwrap_or_default();
        for (k, v) in [
            ("com.docker.swarm.node.id", node),
            ("com.docker.swarm.service.id", json!(service_id)),
            ("com.docker.swarm.service.name", json!(service_name)),
            ("com.docker.swarm.task.id", json!(task_id)),
            ("com.docker.swarm.task.name", json!(name)),
            ("rustainer.swarm.slot", json!(slot.to_string())),
            ("rustainer.swarm.spec", json!(hash)),
        ] {
            labels.insert(k.to_owned(), v);
        }
        // The first network it was put on, or the default bridge. On
        // either, the service's name is a name its tasks answer to.
        let attached = &template["Networks"][0];
        let network = attached["Target"]
            .as_str()
            .filter(|n| is_name(n))
            .unwrap_or("bridge");
        let mut aliases = vec![json!(service_name)];
        aliases.extend(
            attached["Aliases"]
                .as_array()
                .into_iter()
                .flatten()
                .cloned(),
        );
        let restart = match template["RestartPolicy"]["Condition"].as_str() {
            Some("none") => "no",
            Some("on-failure") => "on-failure",
            _ => "always",
        };
        let binds = self.task_files(c, &task_id)?;
        let mut b = [0u8; 32];
        let _ = File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b));
        let container = json!({
            "Id": b.iter().map(|x| format!("{x:02x}")).collect::<String>(),
            "CreatedAt": now(),
            "Image": image,
            "Entrypoint": c["Command"], "Cmd": c["Args"], "Env": c["Env"],
            "WorkingDir": c["Dir"], "User": c["User"], "Hostname": c["Hostname"],
            "Labels": labels,
            "HostConfig": {
                "NetworkMode": network,
                "Binds": binds,
                "Mounts": c["Mounts"],
                "RestartPolicy": { "Name": restart },
                "Memory": template["Resources"]["Limits"]["MemoryBytes"],
                "NanoCpus": template["Resources"]["Limits"]["NanoCPUs"],
            },
            "NetworkingConfig": { "EndpointsConfig": { network: { "Aliases": aliases } } },
        });
        std::fs::write(self.note_path(&name), container.to_string()).map_err(|e| e.to_string())?;
        let args = Self::run_args(&name, &container);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, _, err) = self.capture(&args);
        if code != 0 {
            self.remove_task(&name);
            return Err(String::from_utf8_lossy(&err).trim().to_owned());
        }
        Ok(())
    }

    /// Bring a service's containers to what its specification says:
    /// one running task of the current specification in each slot, and
    /// none beyond. One slot at a time, the old task stopped before
    /// the new one starts - Swarm's own default order for an update.
    fn reconcile(&self, id: &str) -> Vec<String> {
        // One at a time, and always from what is stored now: a command
        // and the watcher may both want the same service, and whichever
        // comes second must not put back what the first replaced.
        let _one = changing();
        let Some(service) = self.service(id) else {
            return Vec::new();
        };
        let service = &service;
        let spec = &service["Spec"];
        // What a task is made from. A change of scale alone is not a
        // change to any task.
        let hash = rustainer_image::registry::sha256_hex(
            format!(
                "{}{}{}",
                spec["TaskTemplate"], spec["EndpointSpec"], spec["Name"]
            )
            .as_bytes(),
        );
        let want = replicas(spec);
        let existing = self.task_containers(id);
        let mut problems = Vec::new();
        for slot in 1..=want {
            let here: Vec<_> = existing.iter().filter(|t| t.0 == slot).collect();
            // A task that was told to run once and has, is done; it is
            // not a task that died.
            let once = spec["TaskTemplate"]["RestartPolicy"]["Condition"] == "none";
            let keep = here
                .iter()
                .find(|t| t.2 == hash && (t.3 || once))
                .map(|t| t.1.clone());
            for t in here.iter().filter(|t| Some(&t.1) != keep.as_ref()) {
                self.remove_task(&t.1);
            }
            if keep.is_none()
                && let Err(why) = self.start_task(service, slot, &hash)
            {
                problems.push(format!(
                    "{}.{slot}: {why}",
                    spec["Name"].as_str().unwrap_or("")
                ));
            }
        }
        for t in existing.iter().filter(|t| t.0 > want || t.0 == 0) {
            self.remove_task(&t.1);
        }
        if let Err(why) = self.publish(service) {
            problems.push(why);
        }
        problems
    }

    /// Every request under `/swarm`, `/nodes`, `/services`, `/tasks`
    /// and their neighbours.
    pub(super) fn swarm_route(
        &self,
        stream: &mut TcpStream,
        req: &http::Request,
        parts: &[&str],
    ) -> std::io::Result<()> {
        let swarm = self.swarm();
        match (req.method.as_str(), parts) {
            ("POST", ["swarm", "init"]) => {
                if swarm.is_some() {
                    return fail(
                        stream,
                        503,
                        "This node is already part of a swarm. Use \"docker swarm leave\" to leave this swarm and join another one.",
                    );
                }
                let node = swarm_id();
                let token = |role: &str| format!("SWMTKN-1-{}-{}-{role}", swarm_id(), swarm_id());
                let made = json!({
                    "ID": swarm_id(), "NodeID": node, "CreatedAt": now(),
                    "JoinTokens": { "Worker": token("worker"), "Manager": token("manager") },
                });
                std::fs::write(self.swarm_dir().join("swarm.json"), made.to_string())?;
                ok(stream, 200, &json!(node))
            }
            ("POST", ["swarm", "join"]) => fail(
                stream,
                501,
                "rustainer's swarm is this one machine: it has no other managers to join and takes no workers",
            ),
            ("POST", ["swarm", "leave"]) => {
                let Some(_) = swarm else {
                    return fail(stream, 503, "This node is not part of a swarm");
                };
                let services = self.services();
                if !services.is_empty() && !truthy(req.param("force")) {
                    return fail(
                        stream,
                        503,
                        "You are attempting to leave the swarm on a node that is participating as a manager. Removing the last manager erases all current state of the swarm. Use `--force` to ignore this message.",
                    );
                }
                let _one = changing();
                let _ = std::fs::remove_dir_all(self.swarm_dir().join("services"));
                for s in &services {
                    let sid = s["ID"].as_str().unwrap_or("");
                    for t in self.task_containers(sid) {
                        self.remove_task(&t.1);
                    }
                    self.unpublish_all(sid, &[]);
                }
                let _ = std::fs::remove_dir_all(self.swarm_dir());
                empty(stream, 200)
            }
            // What a client asks before it creates a service: the
            // image's digest and platforms, to pin and to place by.
            // Answered for an image that is here; for one that is not,
            // the client goes on without, and says so.
            ("GET", ["distribution", rest @ .., "json"]) if !rest.is_empty() => {
                let name = rest.join("/");
                match Store::new(Store::default_root()).local(&name) {
                    Some(image) => ok(
                        stream,
                        200,
                        &json!({
                            "Descriptor": {
                                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                                "digest": image.digest, "size": 0,
                            },
                            "Platforms": [{ "architecture": arch(), "os": "linux" }],
                        }),
                    ),
                    None => fail(stream, 404, &format!("no such image here: {name}")),
                }
            }
            (_, _) if swarm.is_none() => fail(stream, 503, NOT_A_MANAGER),
            ("GET", ["swarm"]) => {
                let s = swarm.unwrap_or_default();
                let created = rfc3339(s["CreatedAt"].as_u64().unwrap_or(0));
                ok(
                    stream,
                    200,
                    &json!({
                        "ID": s["ID"], "Version": { "Index": 1 },
                        "CreatedAt": created, "UpdatedAt": created,
                        "Spec": { "Name": "default", "Labels": {} },
                        "JoinTokens": s["JoinTokens"],
                        "RootRotationInProgress": false, "SubnetSize": 24, "DataPathPort": 4789,
                    }),
                )
            }
            ("GET", ["nodes"]) => ok(stream, 200, &json!([self.node(&swarm.unwrap_or_default())])),
            ("GET", ["nodes", id]) => {
                let node = self.node(&swarm.unwrap_or_default());
                match *id == "self" || node["ID"].as_str().is_some_and(|n| n.starts_with(id)) {
                    true => ok(stream, 200, &node),
                    false => fail(stream, 404, &format!("node {id} not found")),
                }
            }
            ("POST", ["services", "create"]) => {
                let spec: Value = match serde_json::from_slice(&req.body) {
                    Ok(v) => v,
                    Err(e) => return fail(stream, 400, &format!("bad JSON: {e}")),
                };
                let name = spec["Name"].as_str().unwrap_or("");
                // A service's name becomes its containers' names.
                if !is_name(name) || name.contains(['/', ':', '@']) {
                    return fail(stream, 400, &format!("not a valid service name: {name:?}"));
                }
                if self.service(name).is_some() {
                    return fail(
                        stream,
                        409,
                        &format!(
                            "rpc error: code = AlreadyExists desc = name conflicts with an existing object: service {name} already exists"
                        ),
                    );
                }
                let service = json!({
                    "ID": swarm_id(), "Version": { "Index": 1 },
                    "CreatedAt": now(), "UpdatedAt": now(), "Spec": spec,
                });
                self.save_service(&service)?;
                let warnings = self.reconcile(service["ID"].as_str().unwrap_or(""));
                ok(
                    stream,
                    201,
                    &json!({ "ID": service["ID"], "Warnings": if warnings.is_empty() { Value::Null } else { json!(warnings) } }),
                )
            }
            ("GET", ["services"]) => {
                let with_status = truthy(req.param("status"));
                let listed = keep(
                    self.services(),
                    &filters(req),
                    &[
                        ("label", |s, v| has_label(&s["Spec"]["Labels"], v)),
                        ("name", |s, v| {
                            s["Spec"]["Name"].as_str().is_some_and(|n| n.starts_with(v))
                        }),
                        ("id", |s, v| {
                            s["ID"].as_str().is_some_and(|i| i.starts_with(v))
                        }),
                        ("mode", |s, v| {
                            s["Spec"]["Mode"]
                                .get(match v {
                                    "global" => "Global",
                                    _ => "Replicated",
                                })
                                .is_some()
                        }),
                    ],
                );
                match listed {
                    Ok(l) => ok(
                        stream,
                        200,
                        &Value::Array(l.iter().map(|s| self.shown(s, with_status)).collect()),
                    ),
                    Err(e) => fail(stream, 400, &e),
                }
            }
            ("GET", ["services", id, "logs"]) => {
                let Some(service) = self.service(id) else {
                    return fail(stream, 404, &format!("service {id} not found"));
                };
                stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/vnd.docker.multiplexed-stream\r\n\
                      Connection: close\r\n\r\n",
                )?;
                // ponytail: what each task has said so far, one task
                // after another; not followed, and not interleaved by
                // time. `docker logs <task's container>` follows one.
                // With `details`, each line is led by where it came
                // from, which is how the client names the task.
                let details = truthy(req.param("details"));
                let node = self
                    .swarm()
                    .and_then(|s| s["NodeID"].as_str().map(str::to_owned));
                let sid = service["ID"].as_str().unwrap_or("").to_owned();
                for t in self.task_containers(&sid) {
                    let task = t.1.rsplit('.').next().unwrap_or("");
                    let lead = format!(
                        "com.docker.swarm.node.id={},com.docker.swarm.service.id={sid},com.docker.swarm.task.id={task} ",
                        node.as_deref().unwrap_or("")
                    );
                    for (kind, path) in [
                        (1u8, self.paths.stdout_log(&t.1)),
                        (2, self.paths.stderr_log(&t.1)),
                    ] {
                        let bytes = std::fs::read(path).unwrap_or_default();
                        let from = match req.param("tail").and_then(|n| n.parse::<usize>().ok()) {
                            Some(n) => tail_start(&bytes, n),
                            None => 0,
                        };
                        for line in bytes[from..].split_inclusive(|b| *b == b'\n') {
                            match details {
                                true => frame(stream, kind, &[lead.as_bytes(), line].concat())?,
                                false => frame(stream, kind, line)?,
                            }
                        }
                    }
                }
                stream.flush()
            }
            ("GET", ["services", id]) => match self.service(id) {
                Some(s) => ok(stream, 200, &self.shown(&s, false)),
                None => fail(stream, 404, &format!("service {id} not found")),
            },
            ("POST", ["services", id, "update"]) => {
                let Some(mut service) = self.service(id) else {
                    return fail(stream, 404, &format!("service {id} not found"));
                };
                let spec: Value = match serde_json::from_slice(&req.body) {
                    Ok(v) => v,
                    Err(e) => return fail(stream, 400, &format!("bad JSON: {e}")),
                };
                // The version a client read is the version it may
                // change: two updates from one reading are one too many.
                let version = service["Version"]["Index"].as_u64().unwrap_or(0);
                if req.param("version").and_then(|v| v.parse::<u64>().ok()) != Some(version) {
                    return fail(
                        stream,
                        400,
                        "rpc error: code = Unknown desc = update out of sequence",
                    );
                }
                if spec["Name"] != service["Spec"]["Name"] {
                    return fail(stream, 400, "renaming services is not supported");
                }
                service["PreviousSpec"] = service["Spec"].take();
                service["Spec"] = spec;
                service["Version"]["Index"] = json!(version + 1);
                service["UpdatedAt"] = json!(now());
                self.save_service(&service)?;
                let warnings = self.reconcile(service["ID"].as_str().unwrap_or(""));
                ok(
                    stream,
                    200,
                    &json!({ "Warnings": if warnings.is_empty() { Value::Null } else { json!(warnings) } }),
                )
            }
            ("DELETE", ["services", id]) => {
                let Some(service) = self.service(id) else {
                    return fail(stream, 404, &format!("service {id} not found"));
                };
                let sid = service["ID"].as_str().unwrap_or("");
                // The specification first, and under the same lock as
                // the watcher: gone before its tasks are, so nothing
                // can decide they are missing and start them again.
                let _one = changing();
                let _ = std::fs::remove_file(
                    self.swarm_dir()
                        .join("services")
                        .join(format!("{sid}.json")),
                );
                for t in self.task_containers(sid) {
                    self.remove_task(&t.1);
                }
                self.unpublish_all(sid, &[]);
                empty(stream, 200)
            }
            ("GET", ["tasks"]) => {
                let services = self.services();
                let mut tasks = Vec::new();
                for s in &services {
                    for mut t in self.tasks_of(s) {
                        // For the filters below, which ask of a task
                        // things only its service knows.
                        t["Name"] = json!(format!(
                            "{}.{}",
                            s["Spec"]["Name"].as_str().unwrap_or(""),
                            t["Slot"]
                        ));
                        t["ServiceName"] = s["Spec"]["Name"].clone();
                        t["Labels"] = s["Spec"]["TaskTemplate"]["ContainerSpec"]["Labels"].clone();
                        tasks.push(t);
                    }
                }
                let listed = keep(
                    tasks,
                    &filters(req),
                    &[
                        ("service", |t, v| {
                            t["ServiceID"] == *v || t["ServiceName"] == *v
                        }),
                        ("label", |t, v| has_label(&t["Labels"], v)),
                        ("id", |t, v| {
                            t["ID"].as_str().is_some_and(|i| i.starts_with(v))
                        }),
                        ("name", |t, v| {
                            t["Name"].as_str().is_some_and(|n| n.starts_with(v))
                        }),
                        ("node", |t, v| t["NodeID"] == *v),
                        ("desired-state", |t, v| t["DesiredState"] == *v),
                        // What a client waiting for an update asks for:
                        // tasks of the service's current specification.
                        // Bringing a service up to date replaces every
                        // task that is not, so those are all there are.
                        ("_up-to-date", |_, _| true),
                    ],
                );
                match listed {
                    Ok(l) => ok(stream, 200, &Value::Array(l)),
                    Err(e) => fail(stream, 400, &e),
                }
            }
            ("GET", ["tasks", id]) => {
                let found = self
                    .services()
                    .iter()
                    .flat_map(|s| self.tasks_of(s))
                    .find(|t| t["ID"].as_str().is_some_and(|i| i.starts_with(id)));
                match found {
                    Some(t) => ok(stream, 200, &t),
                    None => fail(stream, 404, &format!("task {id} not found")),
                }
            }
            ("POST", [kind @ ("secrets" | "configs"), "create"]) => {
                let one = &kind[..kind.len() - 1];
                let spec: Value = match serde_json::from_slice(&req.body) {
                    Ok(v) => v,
                    Err(e) => return fail(stream, 400, &format!("bad JSON: {e}")),
                };
                let name = spec["Name"].as_str().unwrap_or("");
                if !is_name(name) || name.contains(['/', ':', '@']) {
                    return fail(stream, 400, &format!("not a valid {one} name: {name:?}"));
                }
                if unbase64(spec["Data"].as_str().unwrap_or("")).is_none() {
                    return fail(stream, 400, &format!("the {one}'s data is not base64"));
                }
                if self.object(kind, name).is_some() {
                    return fail(
                        stream,
                        409,
                        &format!(
                            "rpc error: code = AlreadyExists desc = {one} {name} already exists"
                        ),
                    );
                }
                let made = json!({
                    "ID": swarm_id(), "Version": { "Index": 1 },
                    "CreatedAt": now(), "UpdatedAt": now(),
                    "Spec": { "Name": name, "Labels": labels_of(Some(&spec)), "Data": spec["Data"] },
                });
                use std::os::unix::fs::OpenOptionsExt;
                let path = self
                    .swarm_dir()
                    .join(kind)
                    .join(format!("{}.json", made["ID"].as_str().unwrap_or("")));
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(path)
                    .and_then(|mut f| f.write_all(made.to_string().as_bytes()))?;
                ok(stream, 201, &json!({ "ID": made["ID"] }))
            }
            ("GET", [kind @ ("secrets" | "configs")]) => {
                let listed = keep(
                    self.objects(kind),
                    &filters(req),
                    &[
                        ("label", |o, v| has_label(&o["Spec"]["Labels"], v)),
                        ("name", |o, v| {
                            o["Spec"]["Name"].as_str().is_some_and(|n| n.starts_with(v))
                        }),
                        ("id", |o, v| {
                            o["ID"].as_str().is_some_and(|i| i.starts_with(v))
                        }),
                    ],
                );
                match listed {
                    Ok(l) => ok(
                        stream,
                        200,
                        &Value::Array(l.iter().map(|o| Self::object_shown(kind, o)).collect()),
                    ),
                    Err(e) => fail(stream, 400, &e),
                }
            }
            ("GET", [kind @ ("secrets" | "configs"), id]) => match self.object(kind, id) {
                Some(o) => ok(stream, 200, &Self::object_shown(kind, &o)),
                None => fail(
                    stream,
                    404,
                    &format!("{} {id} not found", &kind[..kind.len() - 1]),
                ),
            },
            ("DELETE", [kind @ ("secrets" | "configs"), id]) => {
                let one = &kind[..kind.len() - 1];
                let Some(o) = self.object(kind, id) else {
                    return fail(stream, 404, &format!("{one} {id} not found"));
                };
                let oid = o["ID"].as_str().unwrap_or("");
                let users = self.users_of(kind, oid);
                if !users.is_empty() {
                    return fail(
                        stream,
                        400,
                        &format!(
                            "rpc error: code = InvalidArgument desc = {one} '{}' is in use by the following service{}: {}",
                            o["Spec"]["Name"].as_str().unwrap_or(""),
                            if users.len() > 1 { "s" } else { "" },
                            users.join(", ")
                        ),
                    );
                }
                let _ =
                    std::fs::remove_file(self.swarm_dir().join(kind).join(format!("{oid}.json")));
                empty(stream, 204)
            }
            (method, _) => fail(
                stream,
                501,
                &format!(
                    "{method} /{} is not implemented by rustainer's swarm",
                    parts.join("/")
                ),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pinned_image_is_known_by_its_tag() {
        assert_eq!(task_image("alpine:3.21@sha256:abc"), "alpine:3.21");
        assert_eq!(
            task_image("reg.io:5000/a/b:1@sha256:abc"),
            "reg.io:5000/a/b:1"
        );
        // No tag to fall back to: the digest is all there is.
        assert_eq!(task_image("alpine@sha256:abc"), "alpine@sha256:abc");
        assert_eq!(
            task_image("reg.io:5000/a/b@sha256:abc"),
            "reg.io:5000/a/b@sha256:abc"
        );
        assert_eq!(task_image("alpine:3.21"), "alpine:3.21");
    }

    #[test]
    fn a_service_wants_as_many_tasks_as_it_says() {
        assert_eq!(
            replicas(&json!({ "Mode": { "Replicated": { "Replicas": 3 } } })),
            3
        );
        assert_eq!(
            replicas(&json!({ "Mode": { "Replicated": { "Replicas": 0 } } })),
            0
        );
        assert_eq!(replicas(&json!({ "Mode": { "Global": {} } })), 1);
        assert_eq!(replicas(&json!({})), 1);
        let id = swarm_id();
        assert_eq!(id.len(), 25);
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        );
    }
}
