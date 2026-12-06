//! The supervisor: one process per container, outliving the CLI.
//!
//! ```text
//! rustainer run                              CLI - transient, exits
//!   mkdir <dir>; write config.json
//!   open <dir>/lock O_CLOEXEC; flock         <- O_CLOEXEC is load-bearing
//!   fork/exec self "supervise <id>"          with a handshake pipe on fd 3
//!   read handshake: OK + init_pid, or an error
//!   print the id; exit                       CLI leaves the ancestry
//!   |
//!   '--> rustainer supervise <id>            SUPERVISOR - outlives the CLI
//!          setsid(); PR_SET_CHILD_SUBREAPER
//!          mkfifo exec.fifo; open it O_PATH
//!          stdio pipes, holding both ends
//!          clone3(... | CLONE_PIDFD)
//!          |
//!          '--> container init               PID 1 in its own pidns
//!                 mounts; pivot_root; hostname
//!                 dup2 stdio
//!                 open(exec.fifo, O_WRONLY)  <- BLOCKS until started
//!                 execve(user program)
//!          write state (created); reply OK
//!          poll { exec.fifo, pidfd }         <- never a blocking open
//!          write state (running)
//!          poll { pidfd, stdout, stderr }
//!          on exit: drain and flush the logs, THEN write (exited, code)
//! ```
//!
//! The CLI is never in the container's process ancestry. That single
//! structural fact decides whether detach, `ps` after the CLI exits,
//! exit-code collection and restart policies are features or rewrites, and
//! process ancestry is the one thing in a runtime that cannot be changed
//! incrementally (RND.md §18.2).

use std::io::Write;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::cgroup::{self, Cgroup, Limits};
use crate::firewall::{self, Publish};
use crate::net::{self, Lease};
use crate::security::{self, CapabilitySet, Security, UserSpec};
use crate::state::{self, Lock, Paths, State, Status};
use crate::{Exit, MountPlan, Namespaces, Privileges, Spec, mount, sys};

/// What to do when a container's init exits.
///
/// Docker's set, with Docker's meanings, including the one that surprises
/// people: **`Always` does not restart a container the operator stopped**.
/// A policy that undid `stop` would make `stop` meaningless, so a manual
/// stop is recorded and both `Always` and `UnlessStopped` honour it. The
/// difference between the two is what happens at *boot*, which this
/// engine does not have - there is no daemon to start anything - so here
/// they differ only in name, and that is said rather than papered over.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicy {
    #[default]
    No,
    Always,
    UnlessStopped,
    OnFailure,
}

impl RestartPolicy {
    pub fn parse(s: &str) -> Result<(Self, Option<u32>), String> {
        let (name, max) = match s.split_once(':') {
            Some((n, m)) => (
                n,
                Some(
                    m.parse::<u32>()
                        .map_err(|_| format!("{m:?} is not a number of attempts"))?,
                ),
            ),
            None => (s, None),
        };
        let policy = match name {
            "no" | "" => Self::No,
            "always" => Self::Always,
            "unless-stopped" => Self::UnlessStopped,
            "on-failure" => Self::OnFailure,
            other => {
                return Err(format!(
                    "{other:?} is not a restart policy. Use `no`, `always`, \
                     `unless-stopped`, or `on-failure[:attempts]`."
                ));
            }
        };
        if max.is_some() && policy != Self::OnFailure {
            return Err(format!(
                "a maximum only applies to `on-failure`; {name} restarts \
                 until it is stopped"
            ));
        }
        Ok((policy, max))
    }

    /// Should a container that ended like this be started again?
    fn should_restart(self, exit: Exit, stopped: bool, restarts: u32, max: Option<u32>) -> bool {
        if stopped {
            return false;
        }
        match self {
            Self::No => false,
            Self::Always | Self::UnlessStopped => true,
            Self::OnFailure => {
                let failed = !matches!(exit, Exit::Code(0));
                failed && max.is_none_or(|m| restarts < m)
            }
        }
    }
}

/// How long to wait before restart number `n`.
///
/// Exponential from 100 ms, capped. Without a backoff, a container whose
/// command does not exist is an unbounded fork loop that takes the
/// machine with it - and "the image is wrong" is by far the most common
/// reason a container exits immediately.
fn restart_delay(n: u32) -> std::time::Duration {
    let ms = 100u64.saturating_mul(1u64 << n.min(7));
    std::time::Duration::from_millis(ms.min(10_000))
}

/// The container's bundle, written by the CLI and read by the supervisor.
///
/// Deliberately our own shape rather than an OCI `config.json`: the schema
/// is a **defer safely** item, while the directory layout around it is not
/// (RND.md §18.11). Converting this into the OCI document later touches one
/// file.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    pub id: String,
    pub exe: String,
    pub argv: Vec<String>,
    pub envp: Vec<String>,
    pub hostname: String,
    pub rootfs: Option<String>,
    #[serde(default)]
    pub memory: Option<u64>,
    /// `--memory-reservation`: memory it keeps when the machine is short.
    #[serde(default)]
    pub memory_reservation: Option<u64>,
    #[serde(default)]
    pub cpus: Option<f64>,
    /// `--cpu-shares`, as Docker counts them: 1024 is one share.
    #[serde(default)]
    pub cpu_shares: Option<u64>,
    #[serde(default)]
    pub pids: Option<u64>,
    /// Capabilities kept in the bounding set, by name. `None` means the
    /// default set.
    #[serde(default)]
    pub capabilities: Option<Vec<String>>,
    #[serde(default)]
    pub user: Option<UserSpec>,
    /// A seccomp profile as JSON, or `None` for the default one.
    #[serde(default)]
    pub seccomp: Option<serde_json::Value>,
    /// Install no filter at all.
    ///
    /// A separate flag rather than `seccomp: Some(Null)`, because
    /// `Option<Value>` round-trips a JSON `null` back to `None` - so the
    /// marker for "explicitly unconfined" was indistinguishable from
    /// "unspecified" the moment it passed through the config file.
    #[serde(default)]
    pub seccomp_unconfined: bool,
    /// `--privileged`: this container is not confined.
    ///
    /// Every capability, no syscall filter, nothing in `/proc` masked,
    /// `/sys` and its own cgroup writable, and the host's kernel-log,
    /// fuse, loop and tun devices. It is what a container needs in
    /// order to BE a container engine or a node - and it is root on the
    /// host in every way that matters, which is why it is one explicit
    /// flag and not a set of knobs that could be reached by accident.
    #[serde(default)]
    pub privileged: bool,
    #[serde(default)]
    pub workdir: Option<String>,
    /// Extracted layer directories, lowest first. Empty means `rootfs` is
    /// used directly.
    #[serde(default)]
    pub layers: Vec<String>,
    /// No writable upper: the container's filesystem is read-only.
    #[serde(default)]
    pub read_only: bool,
    /// Where the container's writable upper and work directories go.
    ///
    /// Beside the image layers rather than in the runtime state directory,
    /// because the state directory is often a tmpfs or - inside a
    /// container - an overlayfs, and **overlayfs cannot be an upperdir**.
    /// The kernel says so in as many words, which is now surfaced.
    #[serde(default)]
    pub overlay_dir: Option<String>,
    /// A network namespace of the container's own.
    #[serde(default)]
    pub private_net: bool,
    /// Share the host's process tree instead of having one of its own:
    /// `--pid host`. What a metrics exporter needs to see the host's
    /// processes, and exactly as much exposure as that sounds like.
    #[serde(default)]
    pub host_pid: bool,
    /// Share the host's System V IPC and POSIX message queues: `--ipc
    /// host`.
    #[serde(default)]
    pub host_ipc: bool,
    /// Tell the container that changing identity or ownership worked,
    /// without doing it. For a build step run by a user who has one id
    /// and so cannot do either: see `security()`.
    #[serde(default)]
    pub fake_ids: bool,
    /// Another container whose network this one shares instead of
    /// having its own: `--network container:<id>`. Same interfaces,
    /// same ports, same `localhost`.
    #[serde(default)]
    pub join_net: Option<String>,
    /// The same for System V IPC and POSIX queues: `--ipc container:<id>`.
    #[serde(default)]
    pub join_ipc: Option<String>,
    /// The signal `stop` sends first, when it is not SIGTERM: the
    /// image's `STOPSIGNAL`, or `--stop-signal`.
    #[serde(default)]
    pub stop_signal: Option<i32>,
    /// `--log-opt max-size=`: bytes of output kept in one file before
    /// it is put aside and a new one begun. `None` keeps everything.
    #[serde(default)]
    pub log_max_size: Option<u64>,
    /// `--log-opt max-file=`: how many files that is, the one being
    /// written included. One, unless more are asked for.
    #[serde(default)]
    pub log_max_files: Option<u32>,
    /// `--dns`: the resolvers the container asks, instead of the ones
    /// this machine has.
    #[serde(default)]
    pub dns: Vec<String>,
    /// `--dns-search`: the domains a short name is tried in.
    #[serde(default)]
    pub dns_search: Vec<String>,
    /// `--dns-option`: resolver options, as `resolv.conf` writes them.
    #[serde(default)]
    pub dns_options: Vec<String>,
    /// `--init`: the container's first process is a small one of this
    /// engine's that runs the command as its child, passes signals on
    /// to it, and reaps what is orphaned to it - which the command, as
    /// first process, would have had to do and usually does not.
    #[serde(default)]
    pub init: bool,
    /// `--oom-score-adj`: how readily the kernel kills it when memory
    /// runs out, from -1000 (never) to 1000 (first).
    #[serde(default)]
    pub oom_score_adj: Option<i32>,
    /// `--sysctl`: `(name, value)`, the name dotted as `sysctl` prints it.
    #[serde(default)]
    pub sysctls: Vec<(String, String)>,
    /// `--ulimit`: `(resource number, soft, hard)`.
    #[serde(default)]
    pub rlimits: Vec<(u32, u64, u64)>,
    /// Attach to the bridge and get an address. Implies `private_net`.
    #[serde(default)]
    pub bridge: bool,
    /// Which bridge, when it is not the default one.
    ///
    /// `None` means the engine's own `rustainer0`, which is what every
    /// container used before user-defined networks existed - so an old
    /// container's config still deserialises to exactly what it meant.
    #[serde(default)]
    pub network: Option<net::Network>,
    /// The address handed to this container, recorded so `ps` and teardown
    /// do not have to recompute it.
    #[serde(default)]
    pub ip: Option<String>,
    /// Ports published to the host.
    #[serde(default)]
    pub ports: Vec<Publish>,
    /// Host paths made visible inside the container, in the order given.
    #[serde(default)]
    pub volumes: Vec<mount::VolumeMount>,
    /// The stack this container belongs to, and its service name in it.
    ///
    /// Recorded rather than inferred from the container name. `web-1` may
    /// be a service of the `web` stack or a container somebody named
    /// `web-1`, and a UI that guesses will eventually group two unrelated
    /// things together and call it a stack.
    #[serde(default)]
    pub stack: Option<String>,
    #[serde(default)]
    pub service: Option<String>,
    /// What to do when the container exits.
    #[serde(default)]
    pub restart: RestartPolicy,
    /// Attempts allowed for `on-failure`. `None` is unlimited.
    #[serde(default)]
    pub restart_max: Option<u32>,
    /// Give the container a pseudo-terminal rather than pipes.
    ///
    /// Not cosmetic: `isatty(1)` decides whether a shell prints a prompt
    /// at all, and whether `^C` arrives as a signal or as the byte 0x03.
    #[serde(default)]
    pub tty: bool,
    /// Connect the container's stdin to ours when there is no pty.
    ///
    /// `run -i` without `-t`: a pipe, not a terminal. It is how one
    /// program drives another through a container - `echo x | run -i
    /// image cmd`, and every tool that launches a server and speaks a
    /// protocol to it over stdin and stdout.
    #[serde(default)]
    pub stdin_open: bool,
    /// Extra `/etc/hosts` entries: `(name, address)`.
    ///
    /// How a stack's services find each other. Not DNS - a resolver in
    /// each namespace would be a second service to run, to supervise and
    /// to get wrong, and the set of names in a stack is known before any
    /// of it starts. Writing them into a file the container already has
    /// is the whole feature, and `cat /etc/hosts` is the whole debugging
    /// story.
    #[serde(default)]
    pub peers: Vec<(String, String)>,
    /// Networks it is on besides its first: an interface and an address
    /// on each, and the names of whoever else is there. The first is
    /// still the one its default route leaves by.
    #[serde(default)]
    pub extra_networks: Vec<Attached>,
    /// Other names its network knows it by (`--network-alias`): written
    /// into every peer's `/etc/hosts` beside its id. Two containers with
    /// one alias are two lines, and a resolver takes the first.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Run in a user namespace of our own, mapping our effective ids to
    /// root inside it (stage 11).
    ///
    /// Decided once by the CLI and recorded here rather than probed again
    /// in the supervisor: the two processes must not be able to disagree
    /// about it, because the mount plan is built from one answer and the
    /// clone flags from the other.
    #[serde(default)]
    pub userns: bool,
}

/// The nameservers of a resolv.conf that mean something in another
/// network namespace: everything but the loopback stubs.
fn usable_nameservers(resolv_conf: &str) -> Vec<String> {
    resolv_conf
        .lines()
        .filter_map(|l| l.strip_prefix("nameserver"))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.starts_with("127.") && !s.is_empty())
        .collect()
}

#[test]
fn loopback_stubs_are_not_usable_nameservers() {
    let got = usable_nameservers("# x\nnameserver 127.0.0.53\nnameserver 10.0.2.3\nsearch .\n");
    assert_eq!(got, ["10.0.2.3"]);
}

/// One more network a container is on.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Attached {
    pub network: net::Network,
    pub ip: String,
    /// Which of its interfaces this is: 1 for `eth1`, and so on. Kept,
    /// not counted, so that taking one network away does not rename
    /// the interfaces of the others.
    pub index: u32,
}

impl Config {
    pub fn path(paths: &Paths, id: &str) -> std::path::PathBuf {
        paths.dir(id).join("config.json")
    }
    pub fn store(&self, paths: &Paths) -> std::io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(Self::path(paths, &self.id), bytes)
    }
    pub fn load(paths: &Paths, id: &str) -> std::io::Result<Self> {
        let bytes = std::fs::read(Self::path(paths, id))?;
        serde_json::from_slice(&bytes).map_err(std::io::Error::other)
    }

    pub fn to_spec(&self) -> Spec {
        Spec {
            exe: self.exe.clone().into(),
            argv: self.argv.iter().map(Into::into).collect(),
            envp: self.envp.iter().map(Into::into).collect(),
            hostname: Some(self.hostname.clone().into()),
            workdir: self.workdir.clone().map(Into::into),
            init: self.init,
            net_messages: match (self.bridge, &self.ip) {
                (true, Some(ip)) => {
                    // The container's OWN network, not the default one.
                    // Taking the prefix and gateway from the constants
                    // gave a container on a user-defined network an
                    // address in its subnet and a default route into
                    // somebody else's - which the kernel reports as
                    // ENETUNREACH while configuring eth0, a long way
                    // from the mistake.
                    let n = self.network.clone().unwrap_or_default();
                    ip.parse()
                        .map(|ip| {
                            net::container_messages(&Lease {
                                ip,
                                prefix: n.prefix,
                                gateway: n.gateway,
                            })
                        })
                        .unwrap_or_default()
                }
                _ => Vec::new(),
            },
            namespaces: Namespaces {
                mount: self.rootfs.is_some(),
                net: self.private_net || self.bridge,
                pid: !self.host_pid,
                ipc: !self.host_ipc && self.join_ipc.is_none(),
                user: self.userns,
                ..Namespaces::STAGE1
            },
        }
    }

    pub fn limits(&self) -> Limits {
        Limits {
            memory: self.memory,
            memory_low: self.memory_reservation,
            // Docker's 2..262144 onto cgroup v2's 1..10000, the way
            // every runtime has done it since the two scales met.
            cpu_weight: self
                .cpu_shares
                .map(|s| 1 + (s.clamp(2, 262_144) - 2) * 9999 / 262_142),
            cpus: self.cpus,
            pids: self.pids,
            all_controllers: self.privileged,
        }
    }

    /// The resolved security posture, compiled parent-side.
    pub fn security(&self) -> Result<Security, Error> {
        let keep = match &self.capabilities {
            _ if self.privileged => CapabilitySet::all(),
            None => security::default_capabilities(),
            Some(names) => {
                let mut set = CapabilitySet::empty();
                for n in names {
                    match security::capability_by_name(n) {
                        Some(c) => set |= c,
                        None => {
                            return Err(Error::Io(std::io::Error::other(format!(
                                "unknown capability {n:?}"
                            ))));
                        }
                    }
                }
                set
            }
        };
        let profile = if self.seccomp_unconfined || self.privileged {
            None
        } else {
            match &self.seccomp {
                None => Some(security::default_profile()),
                Some(v) => Some(
                    serde_json::from_value(v.clone())
                        .map_err(|e| security::SeccompError::Parse(e.to_string()))?,
                ),
            }
        };
        // A package manager run as root changes owners and drops to a
        // user of its own as a matter of course: dpkg gives files to
        // `man` and `messagebus`, apt fetches as `_apt`. A user with a
        // single id mapped can do neither, and every `apt-get install`
        // in a build fails on the first of them. So those calls are
        // answered "done" and nothing is done - which is what fakeroot
        // does for the same tools, and the files end up owned by the one
        // user there is, exactly as the layers pulled for this build
        // already are. Only when asked, and it is only asked for a build.
        let profile = profile.map(|mut p| {
            if self.fake_ids && p.default_action == security::Action::Allow {
                p.syscalls.push(security::SyscallRule {
                    names: [
                        "setgroups",
                        "setuid",
                        "setgid",
                        "setreuid",
                        "setregid",
                        "setresuid",
                        "setresgid",
                        "setfsuid",
                        "setfsgid",
                        "chown",
                        "fchown",
                        "fchownat",
                        "lchown",
                    ]
                    .map(String::from)
                    .to_vec(),
                    action: security::Action::Errno,
                    errno: Some(0),
                    args: None,
                });
            }
            p
        });
        let filter = match profile {
            None => Vec::new(),
            Some(p) => security::compile(&p)?,
        };
        Ok(Security::build(keep, self.user.clone(), filter))
    }

    /// `/etc/resolv.conf` for a container, written to the state directory.
    ///
    /// The host's file cannot simply be copied. **`127.0.0.53` is
    /// meaningless inside a container network namespace**: each namespace
    /// has its own loopback, so a container sending to `127.0.0.53:53`
    /// reaches *its own* loopback, where nothing is listening. Since
    /// systemd-resolved is the default on Ubuntu, Fedora and Arch, copying
    /// naively produces a container whose DNS silently never answers -
    /// which every user misdiagnoses as "networking is broken".
    fn write_resolv_conf(&self, dir: &Path) -> std::io::Result<PathBuf> {
        let usable =
            |file: &str| usable_nameservers(&std::fs::read_to_string(file).unwrap_or_default());
        // The ones asked for, if any were: then this machine's are not
        // consulted at all.
        let mut servers = match self.dns.is_empty() {
            true => usable("/etc/resolv.conf"),
            false => self.dns.clone(),
        };
        if servers.is_empty() {
            // systemd-resolved keeps the resolvers it forwards to in a
            // file of its own. They are the right answer, and on a
            // network that blocks outside DNS they are the only one.
            servers = usable("/run/systemd/resolve/resolv.conf");
        }
        if servers.is_empty() {
            // Every nameserver the host has is a local stub, and nothing
            // says where the stub forwards. Fall back to
            // a public resolver and say so in the file, rather than
            // writing something that cannot work.
            servers.push("1.1.1.1".into());
            servers.push("8.8.8.8".into());
        }
        let mut body = String::new();
        if servers.len() == 2 && servers[0] == "1.1.1.1" {
            body.push_str(
                "# The host's resolvers are all on 127.0.0.0/8 (systemd-resolved or similar),\n\
                 # which is a different loopback inside this container's network namespace.\n",
            );
        }
        for s in &servers {
            body.push_str(&format!("nameserver {s}\n"));
        }
        if !self.dns_search.is_empty() {
            body.push_str(&format!("search {}\n", self.dns_search.join(" ")));
        }
        if !self.dns_options.is_empty() {
            body.push_str(&format!("options {}\n", self.dns_options.join(" ")));
        }
        let path = dir.join("resolv.conf");
        std::fs::write(&path, body)?;
        Ok(path)
    }

    fn write_hosts(&self, dir: &Path) -> std::io::Result<PathBuf> {
        let mut body =
            String::from("127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n");
        if let Some(ip) = &self.ip {
            body.push_str(&format!("{ip}\t{}\n", self.hostname));
        }
        for (name, ip) in &self.peers {
            body.push_str(&format!("{ip}\t{name}\n"));
        }
        let path = dir.join("hosts");
        std::fs::write(&path, body)?;
        Ok(path)
    }

    pub fn mount_plan(
        &self,
        cgroup_dir: Option<&Path>,
        state_dir: &Path,
    ) -> Result<Option<MountPlan>, Error> {
        let Some(r) = &self.rootfs else {
            return Ok(None);
        };
        let overlay = if self.layers.is_empty() {
            None
        } else {
            // `upper` and `work` are created as SIBLINGS in one directory.
            // OverlayFS requires them on the same **mount**, and a st_dev
            // comparison accepts configurations the kernel rejects - so
            // the guarantee is structural rather than checked.
            // The upper is created even when read-only: OverlayFS needs
            // two lower layers when there is no upper at all, so leaving
            // it out makes a single-layer image unmountable read-only.
            let (upper, work) = {
                let base = self
                    .overlay_dir
                    .as_ref()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| state_dir.to_path_buf());
                let u = base.join("upper");
                let w = base.join("work");
                std::fs::create_dir_all(&u)?;
                std::fs::create_dir_all(&w)?;
                (Some(u), Some(w))
            };
            Some(mount::Overlay {
                layers: self.layers.iter().map(PathBuf::from).collect(),
                upper,
                work,
                read_only: self.read_only,
            })
        };
        std::fs::create_dir_all(r)?;

        // Thirty lines of file generation that are a PREREQUISITE of
        // bridge networking, not a successor to it. A container with an
        // address, a route and working NAT but no nameserver looks broken
        // in a way every user misdiagnoses.
        let mut binds: Vec<(PathBuf, &str)> = Vec::new();
        if self.bridge {
            binds.push((self.write_resolv_conf(state_dir)?, "etc/resolv.conf"));
            binds.push((self.write_hosts(state_dir)?, "etc/hosts"));
        } else if !self.private_net {
            // The host's network is the container's, so the host's
            // resolvers are reachable exactly as written - a stub on
            // 127.0.0.53 included - and so are its names. Copies, not
            // the files themselves: an image usually has neither, and
            // without them nothing in a `--network host` container can
            // resolve a name.
            //
            // Sharing another container's network means sharing how
            // it resolves names too: its files, not the host's.
            let from = match (&self.join_net, state_dir.parent()) {
                (Some(other), Some(all)) => all.join(other),
                _ => PathBuf::from("/etc"),
            };
            for (name, target) in [("resolv.conf", "etc/resolv.conf"), ("hosts", "etc/hosts")] {
                if let Ok(mut text) = std::fs::read(from.join(name)) {
                    // The names it was given go in beside the host's.
                    if name == "hosts" {
                        for (peer, ip) in &self.peers {
                            text.extend_from_slice(format!("{ip}\t{peer}\n").as_bytes());
                        }
                    }
                    let copy = state_dir.join(name);
                    std::fs::write(&copy, text)?;
                    binds.push((copy, target));
                }
            }
        } else if !self.peers.is_empty() {
            // No network at all, and still names it was told: a
            // container with only loopback can have a service on it,
            // and `--add-host` is how it is given a name.
            binds.push((self.write_hosts(state_dir)?, "etc/hosts"));
        }

        // Built against the CHILD's privileges, not ours: when we are
        // about to clone it into a user namespace of its own, it will have
        // CAP_SYS_ADMIN there and we do not have it here.
        let privs = if self.userns {
            Privileges::probe().in_new_user_namespace()
        } else {
            Privileges::probe()
        };
        let plan = mount::plan(
            Path::new(r),
            privs,
            cgroup_dir,
            overlay.as_ref(),
            &binds,
            &self.volumes,
        )?;
        // A sysctl is only the container's to set if it lives in a
        // namespace the container has to itself. Everything else under
        // /proc/sys is the HOST's setting, and writing it from here would
        // change it for every process on the machine.
        let mut sysctls = Vec::new();
        for (name, value) in &self.sysctls {
            let own_net = self.private_net || self.bridge;
            let allowed = name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                && !name.contains("..")
                && ((name.starts_with("net.") && own_net)
                    || (!self.host_ipc
                        && ["kernel.shm", "kernel.msg", "kernel.sem", "fs.mqueue."]
                            .iter()
                            .any(|p| name.starts_with(p))));
            if !allowed {
                return Err(Error::Sysctl(name.clone()));
            }
            sysctls.push((name.replace('.', "/"), value.clone()));
        }
        let plan = plan.with_settings(&sysctls, &self.rlimits, self.oom_score_adj)?;
        Ok(Some(if self.privileged {
            plan.privileged()
        } else {
            plan
        }))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(
        "--sysctl {0}: not a setting a container can have to itself. Those are `net.*` \
         (with a network of its own) and the IPC ones - `kernel.shm*`, `kernel.msg*`, \
         `kernel.sem`, `fs.mqueue.*` (without --ipc host). Anything else is the host's, \
         and setting it here would change it for every process on the machine"
    )]
    Sysctl(String),
    #[error(transparent)]
    Core(#[from] crate::Error),
    #[error(transparent)]
    Plan(#[from] mount::PlanError),
    #[error(transparent)]
    Cgroup(#[from] cgroup::Error),
    #[error(transparent)]
    Seccomp(#[from] security::SeccompError),
    #[error(transparent)]
    Firewall(#[from] firewall::Error),
    #[error(
        "IPv4 forwarding is off, so a bridged container can reach the bridge and nothing \
         beyond it. Turning it on here would be a destructive change - the kernel resets \
         every other forwarding parameter to its default when ip_forward is written - so \
         run this yourself instead:\n\n    sysctl -w net.ipv4.ip_forward=1\n"
    )]
    ForwardingOff,
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("syscall: {0}")]
    Sys(#[source] sys::Error),

    #[error(
        "bridged networking needs CAP_NET_ADMIN in the user namespace that owns the \
         HOST's network namespace, and this process is in a nested one, which can never \
         have it. Degraded: no bridge, no address, no NAT, so a container cannot reach \
         the network or any other container.\n\n\
         Run `--network none` for a stack with only loopback, or run as root for a \
         bridge. Rootless networking by way of a setuid helper or a userspace TCP/IP \
         stack is deliberately not implemented."
    )]
    BridgeUnprivileged,
    #[error(
        "the container's init process died before it reached the start rendezvous; \
         it never ran the command"
    )]
    DiedBeforeStart,

    #[error(
        "the container {0} is not running, so there is no network or IPC namespace of \
         its to share. Start it first"
    )]
    ShareWith(String),

    #[error("container {id} is {status}, not running")]
    NotRunning { id: String, status: &'static str },
    #[error("joining the container's {ns} namespace: {source}")]
    JoinNamespace {
        ns: &'static str,
        #[source]
        source: sys::Error,
    },
    #[error(
        "{cmd:?} is not in the container's PATH directories. Give an absolute path, \
         or check the image actually contains it."
    )]
    NotFoundInContainer { cmd: String },
}

impl From<sys::Error> for Error {
    fn from(e: sys::Error) -> Self {
        Error::Sys(e)
    }
}

/// The handshake record the supervisor writes back to the CLI on fd 3.
///
/// Fixed-size and positional, because the CLI must be able to tell "the
/// supervisor started and here is the pid" from "it failed" without parsing.
pub const HANDSHAKE_LEN: usize = 5;
const HANDSHAKE_OK: u8 = 1;
const HANDSHAKE_ERR: u8 = 2;
/// The descriptor the CLI puts the handshake pipe on before `execve`.
pub const HANDSHAKE_FD: i32 = 3;

fn handshake_ok(pid: i32) -> [u8; HANDSHAKE_LEN] {
    let p = pid.to_ne_bytes();
    [HANDSHAKE_OK, p[0], p[1], p[2], p[3]]
}

pub fn decode_handshake(record: &[u8]) -> Option<Result<i32, ()>> {
    if record.len() != HANDSHAKE_LEN {
        return None;
    }
    let pid = i32::from_ne_bytes([record[1], record[2], record[3], record[4]]);
    match record[0] {
        HANDSHAKE_OK => Some(Ok(pid)),
        HANDSHAKE_ERR => Some(Err(())),
        _ => None,
    }
}

/// Run one container to completion. Returns how it ended.
///
/// Called in a freshly `execve`'d process, which is what guarantees the
/// single-thread invariant `clone3` depends on.
pub fn supervise(paths: &Paths, id: &str) -> Result<Exit, Error> {
    // Our own session, so a terminal hangup on the shell that launched the
    // CLI cannot reach us: SIGHUP goes to the session leader of the session
    // that terminal controls. `setsid` fails EPERM when we are already a
    // process-group leader - which happens when `supervise` is run straight
    // from an interactive shell - and that is harmless, so tolerate it
    // rather than refusing to start.
    // Called `exe` otherwise, for every container on the machine. The
    // supervisor is started by executing `/proc/self/exe` - which is what
    // makes the CVE-2019-5736 seal work - and the kernel names a process
    // after the final component of the path it executed.
    let _ = sys::set_process_name("rustainer-sup");

    let _ = sys::setsid();

    // For descendants only. The search in `find_new_reaper` never crosses a
    // PID namespace boundary, so this does NOT make us the reaper for
    // anything inside the container - the container's own PID 1 is. It
    // matters for processes we later place in the container from outside,
    // which is `exec`'s problem, not this stage's.
    let _ = sys::set_child_subreaper(Some(rustix::process::getpid()));

    let config = Config::load(paths, id)?;
    let spec = config.to_spec();

    let mut st = State::load(paths, id).unwrap_or_else(|_| {
        State::new(
            id.to_owned(),
            std::iter::once(config.exe.clone())
                .chain(config.argv.iter().skip(1).cloned())
                .collect(),
        )
    });
    st.supervisor_pid = Some(std::process::id() as i32);
    st.supervisor_start_time = state::start_time(std::process::id() as i32);
    st.rootfs.clone_from(&config.rootfs);
    st.hostname = Some(config.hostname.clone());
    st.status = Status::Creating;
    st.stop_requested = false;
    st.store(paths)?;
    // A container being started now has not been stopped, whatever a
    // previous life recorded. `run` creates a fresh directory, so this
    // only matters for a `supervise` run by hand over an old one.
    let _ = std::fs::remove_file(stop_sentinel(paths, id));

    // --- the start rendezvous ------------------------------------------
    let fifo_path = paths.fifo(id);
    if !fifo_path.exists() {
        // 0622, deliberately: the container's init opens this for writing
        // *after* dropping to a non-root user, so a 0600 FIFO owned by the
        // engine would be unopenable and every container would hang at the
        // rendezvous. What contains it is the mode of the state directory,
        // which is asserted 0700 on every startup (RND.md §5.5).
        sys::mkfifo(&cpath(&fifo_path)?, 0o622)?;
    }
    // O_PATH, not O_WRONLY: a write-open would block here, before the child
    // even exists.
    let fifo_opath = sys::open_path_file(&cpath(&fifo_path)?)?;

    // Resource limits and published ports are arranged ONCE, above the
    // restart loop. A restarted container keeps its cgroup, its address
    // and its published ports: the rules name the address, the address is
    // in the config, and tearing the whole lot down and back up between
    // restarts would make a crash-looping container flap the host's
    // firewall several times a second.
    let limits = config.limits();
    let cg = Cgroup::prepare(id, &limits)?;
    if let Some(c) = &cg {
        c.apply(&limits)?;
    }
    let _published = publish_ports(&config)?;

    let mut fifo_once = Some(fifo_opath);
    let mut restarts = 0u32;
    let exit = loop {
        let first_attempt = restarts == 0;

        // --- stdio ----------------------------------------------------------
        //
        // Pipes normally; a pty when `--tty` was asked for, in which case
        // there is only ONE stream. A terminal merges stdout and stderr by
        // construction - they are the same device - so a tty container's log
        // is one file, exactly as Docker's is.
        //
        // The supervisor allocates it rather than the CLI, because the
        // supervisor is what outlives the CLI: `run -dt` has to work, and a
        // master held by a process that has exited is a container whose
        // output goes nowhere.
        let (pty_master, mut pty_slave) = if config.tty {
            let p = crate::pty::open().map_err(Error::Sys)?;
            (Some(p.master), Some(p.slave))
        } else {
            (None, None)
        };
        let (out_r, out_w) = sys::pipe_with(sys::PipeFlags::CLOEXEC)?;
        let (err_r, err_w) = sys::pipe_with(sys::PipeFlags::CLOEXEC)?;
        let stdio = match &pty_slave {
            Some(slave) => crate::child::Stdio {
                stdin: slave.try_clone()?,
                stdout: slave.try_clone()?,
                stderr: slave.try_clone()?,
            },
            None => {
                // Our own stdin when asked, which the CLI handed us for
                // exactly this; /dev/null otherwise, because a container
                // is not entitled to the operator's keyboard by default.
                // Only the first attempt: a restarted container cannot
                // be given input that has already been read.
                let stdin = if config.stdin_open && first_attempt {
                    {
                        use std::os::fd::AsFd;
                        std::io::stdin().as_fd().try_clone_to_owned()?
                    }
                } else {
                    sys::open_devnull()?
                };
                crate::child::Stdio {
                    stdin,
                    stdout: out_w.try_clone()?,
                    stderr: err_w.try_clone()?,
                }
            }
        };

        // Rebuilt per attempt: the mount set lives in the child's mount
        // namespace, which died with the last child. The overlay's upper
        // directory is on disk and is NOT recreated, so a restarted container
        // keeps everything it wrote - which is what Docker does too.
        let mounts = config.mount_plan(cg.as_ref().map(|c| c.dir()), &paths.dir(id))?;

        let network = config.network.clone().unwrap_or_default();
        let mut spawned = crate::spawn(
            &spec,
            mounts,
            crate::Attach {
                // Opened each attempt: the container being shared with
                // may itself have been restarted since the last one.
                join: [(&config.join_net, "net"), (&config.join_ipc, "ipc")]
                    .into_iter()
                    .filter_map(|(id, ns)| Some((id.as_ref()?, ns)))
                    .map(|(other, ns)| {
                        let pid = State::load(paths, other)
                            .ok()
                            .filter(|s| s.observed_status() == Status::Running)
                            .and_then(|s| s.init_pid)
                            .ok_or_else(|| Error::ShareWith(other.clone()))?;
                        let path = std::ffi::CString::new(format!("/proc/{pid}/ns/{ns}"))
                            .map_err(|_| Error::ShareWith(other.clone()))?;
                        sys::open_namespace(&path).map_err(|_| Error::ShareWith(other.clone()))
                    })
                    .collect::<Result<_, _>>()?,
                security: Some(config.security()?),
                stdio: Some(stdio),
                tty: config.tty,
                // Only the first attempt waits to be started. A restart
                // is not a `create`, and there is nobody to send the byte.
                exec_fifo: fifo_once.take(),
                cgroup_fd: cg.as_ref().map(|c| c.fd()),
            },
        )?;

        // Our copies of the child's write ends must go, or the reads below can
        // never see EOF.
        drop(out_w);
        drop(err_w);

        // The host side of the network, before the child is let go. The
        // container's interface has to exist before the container tries to
        // configure it, and the go-ahead is what guarantees the ordering.
        let plumbed = match config.bridge {
            false => Ok(()),
            true => plumb_network(spawned.pid, &network).and_then(|()| {
                config
                    .extra_networks
                    .iter()
                    .try_for_each(|a| attach(spawned.pid, a))
            }),
        };
        if let Err(e) = plumbed {
            let _ = sys::kill_process(
                rustix::process::Pid::from_raw(spawned.pid).unwrap(),
                sys::Signal::KILL,
            );
            let _ = crate::reap_pid(spawned.pid);
            return Err(e);
        }

        st.init_pid = Some(spawned.pid);
        st.init_start_time = state::start_time(spawned.pid);
        st.status = Status::Created;
        st.store(paths)?;

        // Everything the parent owed this child is done.
        spawned.release();

        // Both of these belong to the FIRST attempt only, and the second one
        // is a real bug if it is not guarded: a restarted child was given no
        // `exec_fifo`, so it never opens the rendezvous, so the poll below
        // sees only the pidfd becoming ready and concludes the container
        // "died before it reached the start rendezvous". The restart policy
        // then stops after exactly one restart, reporting a failure that did
        // not happen.
        if first_attempt {
            // --- wait for the start byte, WITHOUT a blocking open ------------
            //
            // The naive version opens the FIFO read side blocking and reads a
            // byte. That deadlocks forever whenever the init process died
            // between create and start, which is trivially reachable: the
            // user's binary does not exist. Polling the FIFO together with a
            // pidfd turns that into a real error instead of a hang, with no
            // background thread and no PID-reuse window.
            let fifo_read = sys::open_read_nonblocking(&cpath(&fifo_path)?)?;
            let started = wait_for_start(&fifo_read, &spawned.pidfd)?;
            if !started {
                // The CLI still gets its answer: a container that was
                // created and then failed to start is reported through
                // its state, as it always was.
                reply_ok(spawned.pid);
                let err = spawned.start_failure().map(Error::Core);
                let status = reap_into(&mut st, spawned.pid);
                st.status = Status::Exited;
                st.exited_at = Some(state::now());
                st.store(paths)?;
                let _ = status;
                return Err(err.unwrap_or(Error::DiedBeforeStart));
            }
        }

        st.status = Status::Running;
        st.started_at = Some(state::now());
        st.store(paths)?;
        // Tell the CLI it may leave - only now, with `running` on disk.
        // Replying at `created` let `run -d` return a moment before the
        // state changed, and whatever ran next (`ps`, a stack counting
        // its replicas, `model run`) could see a container that was up
        // reported as not running.
        if first_attempt {
            reply_ok(spawned.pid);
        }
        crate::events::record(
            paths,
            if first_attempt { "start" } else { "restarted" },
            id,
            serde_json::json!({ "pid": spawned.pid, "restarts": restarts }),
        );

        // Everyone on this network learns about us, and we learn about
        // them. After the state says Running, because that is what the
        // scan looks for - doing it earlier finds nobody, including
        // ourselves.
        if config.bridge {
            refresh_network_hosts(paths, &network.name);
        }

        // --- the steady state ------------------------------------------------
        let limit = (config.log_max_size, config.log_max_files.unwrap_or(1));
        let mut out_log = StampedLog::open(&paths.stdout_log(id), limit)?;
        let mut err_log = StampedLog::open(&paths.stderr_log(id), limit)?;
        match &pty_master {
            Some(master) => {
                // Our own copy of the slave goes first, and deliberately:
                // while ANY descriptor on the slave is open the master never
                // reports EOF, so a relay waiting for one would hang forever
                // after the command exited. The child plan's copies were
                // already dropped in the parent after the clone, for the same
                // reason applied to the error pipe.
                pty_slave.take();
                crate::pty::relay(master, 0, 1, |bytes| {
                    use std::io::Write;
                    let _ = out_log.write_all(bytes);
                });
            }
            None => pump(
                &out_r,
                &err_r,
                &spawned.pidfd,
                &mut out_log,
                &mut err_log,
                // Without a pid namespace nothing dies with init: what it
                // started lives on, holding these pipes open, and the
                // pump would wait on them for ever.
                // ponytail: not done for a tty; `--pid host -t` with
                // children that outlive init would need the same in relay.
                cg.as_ref().filter(|_| config.host_pid),
            )?,
        }

        // Drain and flush the logs BEFORE writing the terminal status. Writing
        // `exited` first and then failing to flush produces a container
        // reported as cleanly exited whose last few KiB of output - the panic
        // message - is gone (RND.md §5.7).
        out_log.flush()?;
        err_log.flush()?;

        // Now that init is gone its `O_CLOEXEC` error pipe is closed, so this
        // cannot block. A failure recorded here means the child reached the
        // start rendezvous and then failed - execve of a missing binary is the
        // common case, and it is the difference between "exited 127" and
        // "exited 127 because /bin/nonexistent does not exist".
        let failure = spawned.start_failure();
        let exit = reap_into(&mut st, spawned.pid);

        // `memory.events`'s `oom_kill` is the only key that means a kill
        // happened; `max` and `oom` do not. Read before the cgroup is removed.
        if let Some(c) = &cg {
            st.oom_killed = c.oom_killed();
        }
        if let Some(e) = &failure {
            eprintln!("rustainer: {e}");
            st.error = Some(e.to_string());
        }
        st.status = Status::Exited;
        st.exited_at = Some(state::now());
        st.stop_requested = stop_was_requested(paths, id);
        st.store(paths)?;
        // And the network learns we are gone. A stale entry is worse
        // than a missing one: a name resolving to an address nothing
        // answers on gives a connection timeout instead of a lookup
        // failure, which is a much longer afternoon.
        if config.bridge {
            refresh_network_hosts(paths, &network.name);
        }
        crate::events::record(
            paths,
            "die",
            id,
            serde_json::json!({ "exit": st.exit_code, "signal": st.signal, "oom": st.oom_killed }),
        );

        // --- restart? --------------------------------------------------------
        //
        // The flag is re-read from DISK rather than taken from our own copy:
        // `stop` is another process, and the whole point of the flag is that
        // it was set after we last wrote the file. A policy that restarted a
        // container the operator had just stopped would make `stop`
        // meaningless.
        //
        // A directory that is GONE counts as a stop too. `remove` skips
        // the stop path for a container it finds already exited - which
        // is exactly what a container in restart backoff looks like -
        // and without this the supervisor wakes from the backoff, starts
        // a container whose record has just been deleted, and then waits
        // on it forever: a process nothing lists and nothing can stop.
        let stopped = stop_was_requested(paths, id) || !paths.dir(id).exists();
        if !config
            .restart
            .should_restart(exit, stopped, restarts, config.restart_max)
        {
            break exit;
        }

        restarts += 1;
        let delay = restart_delay(restarts);
        crate::events::record(
            paths,
            "restart",
            id,
            serde_json::json!({ "attempt": restarts, "after_ms": delay.as_millis() as u64 }),
        );
        st.restarts = restarts;
        st.error = None;
        st.store(paths)?;
        // Backoff before, not after: without it a container whose command
        // does not exist is an unbounded fork loop, and "the image is wrong"
        // is by far the most common reason one exits immediately.
        std::thread::sleep(delay);
        // Again, because the sleep is where the window is - up to ten
        // seconds of it, and `stop` or `rm` landing inside it is the
        // normal case, not the rare one. A container that exits at once
        // spends nearly all of its life in here, so `stop` almost never
        // arrives anywhere else.
        if !paths.dir(id).exists() {
            // Nothing left to write to: the record this process exists
            // to maintain has been deleted underneath it.
            break exit;
        }
        if stop_was_requested(paths, id) {
            // Recorded before leaving. Breaking out quietly would make
            // `ps` report a container that stopped on its own, and the
            // entire point of the flag is that somebody asked it to.
            st.stop_requested = true;
            st.store(paths)?;
            break exit;
        }
    };

    if let Some(c) = &cg {
        c.remove();
    }
    Ok(exit)
}

fn cpath(p: &Path) -> Result<std::ffi::CString, Error> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(p.as_os_str().as_bytes())
        .map_err(|_| Error::Io(std::io::Error::other("path contains an interior NUL")))
}

/// A log file, and beside it a record of when its bytes arrived.
///
/// The log stays exactly what the container wrote: `logs` prints it
/// byte for byte and nothing that reads it has to know about
/// timestamps. The times go in `<log>.idx` as `offset usec` lines, and
/// a reader that wants them looks up the offset of the line it is
/// showing.
///
/// At most one entry per [`STAMP_EVERY`], so a container printing a
/// million lines a second costs ten index lines a second and not a
/// million; the price is that timestamps are accurate to a tenth of a
/// second, which is finer than anybody reads a log at.
///
/// With a size limit, a file that has reached it is put aside as
/// `<log>.1` - the one before it as `.2`, and so on up to the number
/// kept - and a new one begun. Without one a container that never stops
/// talking fills the disk, which is the one thing a log must not do.
pub(crate) struct StampedLog {
    path: PathBuf,
    file: std::fs::File,
    idx: Option<std::fs::File>,
    offset: u64,
    stamped_at: Option<std::time::Instant>,
    /// The size a file may reach, and how many files are kept.
    limit: (Option<u64>, u32),
}

/// A log file's name with something after it: `.idx`, `.1`, `.1.idx`.
fn beside(log: &Path, suffix: &str) -> PathBuf {
    let mut name = log.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

const STAMP_EVERY: std::time::Duration = std::time::Duration::from_millis(100);

impl StampedLog {
    fn open(p: &Path, limit: (Option<u64>, u32)) -> std::io::Result<Self> {
        let file = log_file(p)?;
        let offset = file.metadata()?.len();
        Ok(Self {
            path: p.to_owned(),
            file,
            // Best effort: a log without times is still a log.
            idx: log_file(&beside(p, ".idx")).ok(),
            offset,
            stamped_at: None,
            limit,
        })
    }

    /// Put the full file aside and begin another. Each older one moves
    /// up a number, and the one past the last kept is gone.
    fn rotate(&mut self) -> std::io::Result<()> {
        let kept = self.limit.1.max(1);
        let aside = |n: u32| beside(&self.path, &format!(".{n}"));
        for n in (1..kept).rev() {
            let (from, from_idx) = match n {
                1 => (self.path.clone(), beside(&self.path, ".idx")),
                n => (aside(n - 1), beside(&aside(n - 1), ".idx")),
            };
            let _ = std::fs::rename(&from_idx, beside(&aside(n), ".idx"));
            let _ = std::fs::rename(&from, aside(n));
        }
        // Only one kept: there is nowhere to put it, and it goes.
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(beside(&self.path, ".idx"));
        self.file = log_file(&self.path)?;
        self.idx = log_file(&beside(&self.path, ".idx")).ok();
        self.offset = 0;
        self.stamped_at = None;
        Ok(())
    }
}

impl Write for StampedLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.limit.0.is_some_and(|max| self.offset >= max.max(1)) {
            self.rotate()?;
        }
        if self.stamped_at.is_none_or(|t| t.elapsed() >= STAMP_EVERY)
            && let Some(idx) = &mut self.idx
        {
            let usec = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_micros())
                .unwrap_or(0);
            let _ = writeln!(idx, "{} {usec}", self.offset);
            self.stamped_at = Some(std::time::Instant::now());
        }
        let n = self.file.write(buf)?;
        self.offset += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

fn log_file(p: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(p)
}

fn reply_ok(pid: i32) {
    // fd 3 is the handshake pipe when the CLI started us; when a human runs
    // `supervise` by hand it is simply absent, and that is not an error.
    let fd = unsafe { OwnedFd::from_raw_fd(HANDSHAKE_FD) };
    if rustix::fs::fstat(&fd).is_ok() {
        let _ = sys::write(&fd, &handshake_ok(pid));
    }
    drop(fd);
}

/// `true` if the start byte arrived, `false` if init died first.
fn wait_for_start(fifo: &OwnedFd, pidfd: &OwnedFd) -> Result<bool, Error> {
    loop {
        let mut fds = [
            sys::PollFd::new(fifo, sys::PollFlags::IN),
            sys::PollFd::new(pidfd, sys::PollFlags::IN),
        ];
        match sys::poll(&mut fds, None) {
            Ok(_) => {}
            Err(sys::Error::INTR) => continue,
            Err(e) => return Err(e.into()),
        }
        if !fds[0].revents().is_empty() {
            let mut b = [0u8; 1];
            match sys::read(fifo, &mut b) {
                // A writer opened and closed without writing can only mean
                // the init process died at exactly that point.
                Ok(0) => return Ok(false),
                Ok(_) => return Ok(true),
                Err(sys::Error::AGAIN) | Err(sys::Error::INTR) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        if !fds[1].revents().is_empty() {
            return Ok(false);
        }
    }
}

/// Copy the container's output until it exits, then drain what is left.
fn pump(
    out_r: &OwnedFd,
    err_r: &OwnedFd,
    pidfd: &OwnedFd,
    out_log: &mut StampedLog,
    err_log: &mut StampedLog,
    kill_on_exit: Option<&Cgroup>,
) -> Result<(), Error> {
    let mut out_open = true;
    let mut err_open = true;
    let mut exited = false;

    while !exited || out_open || err_open {
        let mut fds = Vec::with_capacity(3);
        if out_open {
            fds.push(sys::PollFd::new(out_r, sys::PollFlags::IN));
        }
        if err_open {
            fds.push(sys::PollFd::new(err_r, sys::PollFlags::IN));
        }
        if !exited {
            fds.push(sys::PollFd::new(pidfd, sys::PollFlags::IN));
        }
        if fds.is_empty() {
            break;
        }
        match sys::poll(&mut fds, None) {
            Ok(_) => {}
            Err(sys::Error::INTR) => continue,
            Err(e) => return Err(e.into()),
        }

        let mut i = 0;
        if out_open {
            if !fds[i].revents().is_empty() {
                out_open = copy_once(out_r, out_log, 1)?;
            }
            i += 1;
        }
        if err_open {
            if !fds[i].revents().is_empty() {
                err_open = copy_once(err_r, err_log, 2)?;
            }
            i += 1;
        }
        if !exited && !fds[i].revents().is_empty() {
            exited = true;
            if let Some(c) = kill_on_exit {
                let _ = c.kill_all();
            }
            // Do NOT break here. The pipes may still hold output the
            // container wrote just before dying, and dropping it would make
            // a crash look like a silent exit.
        }
    }
    Ok(())
}

/// One read; `false` once the pipe is at EOF.
fn copy_once(src: &OwnedFd, log: &mut StampedLog, passthrough: i32) -> Result<bool, Error> {
    let mut buf = [0u8; 8192];
    match sys::read(src, &mut buf) {
        Ok(0) => Ok(false),
        Ok(n) => {
            log.write_all(&buf[..n])?;
            // Also to our own stdout/stderr. Detached, those are /dev/null
            // and this costs a write to nowhere; in the foreground they are
            // the user's terminal. One path, no branch.
            let mut out = unsafe { std::mem::ManuallyDrop::new(OwnedFd::from_raw_fd(passthrough)) };
            let _ = sys::write(&mut *out, &buf[..n]);
            Ok(true)
        }
        Err(sys::Error::AGAIN) | Err(sys::Error::INTR) => Ok(true),
        Err(_) => Ok(false),
    }
}

fn reap_into(st: &mut State, pid: i32) -> Exit {
    match crate::reap_pid(pid) {
        Ok(Exit::Code(c)) => {
            st.exit_code = Some(c);
            st.signal = None;
            Exit::Code(c)
        }
        Ok(Exit::Signal(s)) => {
            // Kept as a signal, never flattened into 128+N: the distinction
            // is the difference between "the program chose to fail" and
            // "something killed it", and the OOM case later needs it.
            st.exit_code = None;
            st.signal = Some(s);
            Exit::Signal(s)
        }
        Err(_) => {
            st.exit_code = None;
            st.signal = None;
            Exit::Code(-1)
        }
    }
}

/// Everything a container published, undone when this is dropped.
///
/// RAII rather than a call at the end of `supervise`, because everything
/// between the publish and the teardown can return early with `?`. This is
/// the only place in the project where leftover state is a **security
/// hole** rather than a failure: a DNAT without its filter accept merely
/// does not work, whereas rules outliving their container are inherited by
/// whichever container is handed that address next (RND.md §17).
struct Published {
    /// Which bridge the rules were written for, so the teardown removes
    /// the ones that exist rather than the ones a default would name.
    bridge: String,
    /// Dropped first, so the listener stops before the rules go.
    ///
    /// Child PROCESSES, not threads: the supervisor must still be able
    /// to call `clone3`, and `clone3` refuses a process that has ever
    /// had a second thread.
    forwarders: Vec<crate::proxy::Child>,
    ports: Vec<Publish>,
}

impl Drop for Published {
    fn drop(&mut self) {
        // Stop listening before removing the rules, so there is no window
        // in which the port is reachable but no longer authorised.
        self.forwarders.clear();
        unpublish_ports_on(&self.ports, &self.bridge);
    }
}

/// Publish every requested port: rules first, then the listener.
///
/// Partial failure is undone by dropping the half-built [`Published`], so
/// there is one rollback path rather than one per failure point.
fn publish_ports(config: &Config) -> Result<Published, Error> {
    let bridge = config
        .network
        .as_ref()
        .map(|n| n.bridge.clone())
        .unwrap_or_else(|| net::BRIDGE.to_owned());
    let mut out = Published {
        bridge: bridge.clone(),
        forwarders: Vec::new(),
        ports: Vec::new(),
    };
    if config.ports.is_empty() {
        return Ok(out);
    }
    // The container's own bridge: a DNAT scoped to the wrong interface
    // translates nothing, and the symptom is a published port that is
    // open and silent.
    let fw = firewall::detect().ok_or(firewall::Error::NoBackend)?;
    for p in &config.ports {
        // Recorded BEFORE the rules are written. `publish` writes two
        // rules and can fail between them, so a failed publish has still
        // mutated the host and the rollback has to know about it.
        out.ports.push(*p);
        fw.publish(p, &bridge)?;
        // The forwarder covers `curl localhost:<port>`, which no firewall
        // rule can: loopback is deliberately excluded from destination NAT.
        out.forwarders
            .push(crate::proxy::Child::start("/proc/self/exe", *p).map_err(Error::Io)?);
    }
    Ok(out)
}

/// Idempotent: removing a rule that is not there is not an error, which is
/// what lets both the rollback and the teardown call it blindly.
fn unpublish_ports(ports: &[Publish]) {
    unpublish_ports_on(ports, net::BRIDGE);
}

fn unpublish_ports_on(ports: &[Publish], bridge: &str) {
    if ports.is_empty() {
        return;
    }
    if let Some(fw) = firewall::detect() {
        for p in ports {
            fw.unpublish(p, bridge);
        }
    }
}

/// Create the bridge if needed, make a veth pair, and put the peer
/// straight into the container's namespace.
///
/// The largest irreversible host mutation in the project is here: a bridge
/// holding an address and an on-link route reserves a subnet as far as any
/// future allocator is concerned. It is created once and reused, never per
/// container.
fn plumb_network(pid: i32, n: &net::Network) -> Result<(), Error> {
    // Stage 11: rootless, every one of these operations fails with EPERM
    // and the bare errno names nothing. The gate is CAP_NET_ADMIN in the
    // user namespace that owns the TARGET namespace - here the host's,
    // which is owned by the initial one - so a nested namespace cannot
    // reach it however much capability it holds inside itself.
    //
    // Translated at the boundary rather than guarded at the top, because
    // "are we allowed to do this" has no honest answer short of trying:
    // under `unshare --user --net` the host side is our own new namespace
    // and these calls genuinely do succeed.
    match plumb(pid, n) {
        Err(Error::Sys(sys::Error::PERM)) => Err(Error::BridgeUnprivileged),
        other => other,
    }
}

/// Every user-defined network's bridge, read from the records the CLI
/// writes.
///
/// Read rather than remembered: the supervisor is started once per
/// container and a network may have been created since, so a cached list
/// would isolate against yesterday's set.
fn known_networks() -> Vec<net::Network> {
    let dir = crate::state::Paths::data_root().join("networks");
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.path().extension().and_then(|x| x.to_str()) != Some("json") {
                continue;
            }
            if let Ok(t) = std::fs::read_to_string(e.path())
                && let Ok(n) = serde_json::from_str::<net::Network>(&t)
            {
                out.push(n);
            }
        }
    }
    out
}

fn plumb(pid: i32, n: &net::Network) -> Result<(), Error> {
    // Named by pid: short enough for IFNAMSIZ and unique while the
    // container lives, which is exactly as long as the interface does.
    plumb_as(pid, n, &format!("rtv{pid}"), "eth0")
}

/// The host end of a container's interface on its `index`th extra
/// network.
pub fn extra_host_if(pid: i32, index: u32) -> String {
    format!("rtv{pid}x{index}")
}

/// Put a container on one more network: a second veth pair, its peer
/// in the container as `eth<index>`, with an address there and no
/// route of its own - what is on that network is on-link, and
/// everything else still leaves by the first.
///
/// The container's own interface is configured from out here, by a
/// netlink socket opened inside its network namespace: this process
/// steps in, opens the socket, and steps back. That works on a
/// container that is already running, which is what `network connect`
/// needs, and leaves the child's own start-up alone.
pub fn attach(pid: i32, a: &Attached) -> Result<(), Error> {
    let peer = format!("eth{}", a.index);
    plumb_as(pid, &a.network, &extra_host_if(pid, a.index), &peer)?;
    let ip: std::net::Ipv4Addr = a.ip.parse().map_err(|_| sys::Error::INVAL)?;
    let path = |p: String| std::ffi::CString::new(p).map_err(|_| sys::Error::INVAL);
    let own = sys::open_namespace(&path("/proc/self/ns/net".into())?)?;
    let theirs = sys::open_namespace(&path(format!("/proc/{pid}/ns/net"))?)?;
    sys::setns(&theirs, libc::CLONE_NEWNET)?;
    let configured = (|| -> Result<(), sys::Error> {
        let nl = net::Netlink::open()?;
        let index = net::index_of(&path(peer.clone())?).ok_or(sys::Error::NODEV)?;
        // Before it is up, so nothing ever hears the random one.
        nl.request(&net::set_mac(&peer, net::mac_for(ip)))?;
        nl.request(&net::link_up(&peer))?;
        nl.request(&net::add_address(index, ip, a.network.prefix))
    })();
    // Back out before anything else is said: a supervisor left in its
    // container's namespace would publish ports and write firewall
    // rules in there, and nothing would say so.
    sys::setns(&own, libc::CLONE_NEWNET)?;
    Ok(configured?)
}

fn plumb_as(pid: i32, n: &net::Network, host_if: &str, peer: &str) -> Result<(), Error> {
    let nl = net::Netlink::open()?;

    // The bridge, once. `EEXIST` is the normal case after the first
    // container and is not an error.
    if net::if_index(&n.bridge).is_none() {
        match nl.request(&net::create_bridge(&n.bridge)) {
            Ok(()) | Err(sys::Error::EXIST) => {}
            Err(e) => return Err(e.into()),
        }
        let idx = net::if_index(&n.bridge).ok_or(sys::Error::NODEV)?;
        match nl.request(&net::add_address(idx, n.gateway, n.prefix)) {
            Ok(()) | Err(sys::Error::EXIST) => {}
            Err(e) => return Err(e.into()),
        }
        nl.request(&net::link_up(&n.bridge))?;
    }
    let bridge_idx = net::if_index(&n.bridge).ok_or(sys::Error::NODEV)?;

    // The container's namespace, as a descriptor. The peer goes straight
    // into it, so its interface never appears on the host even briefly.
    let ns = std::fs::File::open(format!("/proc/{pid}/ns/net")).map(std::os::fd::OwnedFd::from)?;
    nl.request(&net::create_veth(host_if, peer, &ns))?;
    nl.request(&net::set_master(host_if, bridge_idx))?;
    nl.request(&net::link_up(host_if))?;

    // Checked here rather than first, because of which refusal is useful.
    // Forwarding being off is something the operator can fix in one
    // command; not having CAP_NET_ADMIN over the host's namespace is
    // something they cannot fix at all without becoming root. Reporting
    // the fixable one first sends a rootless user off to run a sysctl
    // that changes nothing about their problem. So the operations that
    // need the capability go first, and whichever genuinely blocks us is
    // the one we name.
    if !net::ip_forward_enabled() {
        return Err(Error::ForwardingOff);
    }

    // Source NAT, so replies can find their way back. Without it a
    // container sends packets and never receives one: the rest of the
    // internet has no route to RFC 1918 space, so the SYN-ACK is dropped
    // and the failure looks like "everything times out".
    let fw = firewall::detect().ok_or(firewall::Error::NoBackend)?;
    fw.ensure_masquerade(n.gateway, n.prefix, &n.bridge)?;
    // And the forward path. A FORWARD policy of DROP - set by Kubernetes,
    // libvirt, firewalld and most cloud images - silently blackholes every
    // container's egress, with a correct address, route and NAT rule in
    // place. The symptom is "everything times out".
    if fw.foreign_drop_policy() {
        eprintln!(
            "rustainer: this host has a FORWARD policy of DROP that something else set. \
             Accept rules for {} have been added to our own chain; if another ruleset \
             drops the packet first, containers will have no egress.",
            n.bridge
        );
    }
    fw.ensure_forward(&n.bridge)?;

    // Every bridge we know about, so the chain is correct as a whole
    // rather than only for the network this container happens to be on.
    // Rebuilt from empty each time, which is what makes a removed
    // network stop being isolated against.
    let known = known_networks();
    let mut bridges: Vec<String> = vec![net::BRIDGE.to_owned()];
    bridges.extend(known.iter().map(|k| k.bridge.clone()));
    bridges.sort();
    bridges.dedup();
    let internal: Vec<String> = known
        .into_iter()
        .filter(|k| k.internal)
        .map(|k| k.bridge)
        .collect();
    if bridges.len() > 1 {
        fw.ensure_isolation(&bridges, &internal)?;
    }
    Ok(())
}

/// Send a running container's first process one signal, and nothing
/// else: no grace period, no record that it was asked to stop.
pub fn signal(paths: &Paths, id: &str, signal: i32) -> Result<(), Error> {
    let st = State::load(paths, id)?;
    let pid = match (st.observed_status(), st.init_pid) {
        (Status::Running, Some(pid)) => pid,
        _ => return Err(Error::DiedBeforeStart),
    };
    let rpid = rustix::process::Pid::from_raw(pid).ok_or(Error::DiedBeforeStart)?;
    let signal = sys::Signal::from_named_raw(signal).ok_or(Error::DiedBeforeStart)?;
    // A frozen process does not see a signal until it thaws; Docker
    // leaves it frozen, and the signal waiting, and so does this.
    sys::kill_process(rpid, signal).map_err(|_| Error::DiedBeforeStart)
}

/// Stop a container: `SIGTERM`, a grace period, then `SIGKILL`.
///
/// The grace period is real, not decorative. A container whose PID 1 never
/// installed a `SIGTERM` handler **ignores it** — a namespace's init has no
/// default disposition. Worse, it cannot even kill itself: `SIGNAL_UNKILLABLE`
/// drops `SIGKILL` too when the sender is inside the namespace with
/// `SIG_DFL`. Only a signal from an ancestor namespace gets through, which
/// is why this runs here and not in the container.
/// Rewrite the `/etc/hosts` of every container on a network so they can
/// find each other by name.
///
/// # Why not DNS
///
/// Docker runs a resolver at 127.0.0.11 inside each container's network
/// namespace. That needs a process living in that namespace, and this
/// engine has no daemon to be one - a per-container resolver would be a
/// second thing to supervise, and a crashed one is a container whose
/// networking is silently half-broken.
///
/// The file is already bind-mounted from the state directory, so writing
/// it again is all it takes: `std::fs::write` truncates the same inode
/// and the container sees the new contents on its next lookup. glibc and
/// musl both re-read `/etc/hosts` per lookup, so nothing has to be told.
///
/// The honest limit, stated rather than discovered: this resolves names,
/// not records. No SRV, no round-robin over several addresses for one
/// name, and a process that cached a lookup before a peer appeared keeps
/// its answer. In exchange, `cat /etc/hosts` is the whole debugging
/// story.
pub fn refresh_network_hosts(paths: &Paths, _network: &str) {
    // One at a time. This looks at every container and then writes
    // what it saw; a container stopped and started again has two
    // supervisors doing it at once - the old one on its way out and the
    // new one on its way in - and whichever looked first could write
    // last, leaving every peer without the container that had just
    // come back. Under the lock, the one that writes last also looked
    // last. Best effort: without the lock it is as it was.
    let containers = paths.containers();
    let _one_at_a_time = Lock::acquire(
        &containers
            .parent()
            .unwrap_or(&containers)
            .join("hosts.lock"),
    )
    .ok();
    // Every running container on a bridge: the networks it is on, with
    // its address on each, and every name it answers to. A container
    // may be on several, so one network's change is looked at as part
    // of the whole rather than by itself.
    struct Member {
        id: String,
        on: Vec<(String, String)>,
        names: Vec<String>,
    }
    let mut members: Vec<Member> = Vec::new();
    for id in paths.list().unwrap_or_default() {
        let Ok(cfg) = Config::load(paths, &id) else {
            continue;
        };
        if !cfg.bridge {
            continue;
        }
        let running = State::load(paths, &id)
            .map(|s| matches!(s.observed_status(), Status::Running | Status::Created))
            .unwrap_or(false);
        let Some(ip) = cfg.ip.clone().filter(|_| running) else {
            continue;
        };
        let first = cfg
            .network
            .as_ref()
            .map_or_else(|| "bridge".to_owned(), |n| n.name.clone());
        let mut on = vec![(first, ip)];
        on.extend(
            cfg.extra_networks
                .iter()
                .map(|a| (a.network.name.clone(), a.ip.clone())),
        );
        // The container id, which is what `ps` shows; the hostname,
        // which is what a config file inside the container is likely
        // to name; and its aliases.
        let mut names = vec![id.clone()];
        for n in std::iter::once(&cfg.hostname).chain(&cfg.aliases) {
            if !names.contains(n) {
                names.push(n.clone());
            }
        }
        members.push(Member { id, on, names });
    }
    // In one order for everybody, so that "starting after myself" below
    // means a different first peer for each container.
    members.sort_by(|a, b| a.id.cmp(&b.id));

    for (at, me) in members.iter().enumerate() {
        let Ok(cfg) = Config::load(paths, &me.id) else {
            continue;
        };
        let mut body =
            String::from("127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n");
        // Itself, by every name, at its first address.
        for name in
            std::iter::once(&cfg.hostname).chain(me.names.iter().filter(|n| **n != cfg.hostname))
        {
            body.push_str(&format!("{}\t{name}\n", me.on[0].1));
        }
        // Each container lists its peers starting from the one after
        // itself. Where several share a name - the replicas of a
        // service - a resolver takes the first line it finds, and this
        // way the clients do not all find the same one. It spreads
        // them; it does not rotate, which a hosts file cannot do.
        for peer in members.iter().cycle().skip(at + 1).take(members.len() - 1) {
            // Reached at its address on the first network the two
            // share. With none in common it is not a peer at all.
            let shared = me
                .on
                .iter()
                .find_map(|(net, _)| peer.on.iter().find(|(n, _)| n == net).map(|(_, ip)| ip));
            if let Some(ip) = shared {
                for name in &peer.names {
                    body.push_str(&format!("{ip}\t{name}\n"));
                }
            }
        }
        // A stack's own peer list still applies, and is kept.
        for (name, ip) in &cfg.peers {
            body.push_str(&format!("{ip}\t{name}\n"));
        }
        let _ = overwrite_in_place(&paths.dir(&me.id).join("hosts"), body);
    }
}

/// Replace a file's contents with no moment at which it is empty.
///
/// `std::fs::write` truncates and then writes, and a container reading
/// `/etc/hosts` between the two finds no names at all - not even its
/// own. Renaming a new file over it, the usual answer, is not available:
/// the container has this inode bind-mounted, and a rename would leave
/// it holding the old one. So it is one write over the old bytes, padded
/// with newlines when the new text is shorter. The file never shrinks,
/// which for a hosts file costs some blank lines.
fn overwrite_in_place(path: &Path, body: String) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let old = file.metadata()?.len() as usize;
    let mut bytes = body.into_bytes();
    if bytes.len() < old {
        bytes.resize(old, b'\n');
    }
    file.write_all_at(&bytes, 0)
}

#[test]
fn overwriting_in_place_never_shrinks_the_file() {
    let p = std::env::temp_dir().join(format!("rustainer-hosts-{}", std::process::id()));
    std::fs::write(&p, "a long first version\n").unwrap();
    overwrite_in_place(&p, "short\n".into()).unwrap();
    assert_eq!(
        std::fs::read_to_string(&p).unwrap(),
        "short\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n"
    );
    std::fs::remove_file(&p).unwrap();
}

/// Where a requested stop is recorded.
///
/// A file of its own, and not a field in `state.json`, because the two
/// writers are different processes. The supervisor rewrites the whole
/// state file several times per restart from its own in-memory copy, so
/// a flag set there by `stop` is overwritten within milliseconds - and
/// the symptom is `--restart always` cheerfully undoing a stop, which is
/// exactly the behaviour the flag exists to prevent.
///
/// Two writers, two files, no lock needed: existence is the whole value.
fn stop_sentinel(paths: &Paths, id: &str) -> std::path::PathBuf {
    paths.dir(id).join("stop-requested")
}

pub fn stop_was_requested(paths: &Paths, id: &str) -> bool {
    stop_sentinel(paths, id).exists()
}

pub fn stop(paths: &Paths, id: &str, grace: std::time::Duration) -> Result<(), Error> {
    // Recorded BEFORE the signal, not after. The supervisor reads it the
    // moment its child dies, and between the signal and a later write
    // there is a window in which it sees nothing and restarts the
    // container that was just stopped.
    let _ = std::fs::write(stop_sentinel(paths, id), b"");
    crate::events::record(paths, "stop", id, serde_json::json!({}));
    let st = State::load(paths, id)?;
    if st.observed_status() != Status::Running && st.observed_status() != Status::Created {
        return Ok(());
    }
    let Some(pid) = st.init_pid else {
        return Ok(());
    };
    if !state::alive(pid, st.init_start_time) {
        return Ok(());
    }
    // A frozen process does not see a signal until it thaws, and the
    // grace period would pass with nobody listening.
    let _ = cgroup::freeze(pid, id, false);
    let rpid = rustix::process::Pid::from_raw(pid).ok_or(Error::DiedBeforeStart)?;
    // What the image asked to be stopped with: nginx finishes its
    // requests on QUIT, PostgreSQL shuts down fast on INT.
    let first = Config::load(paths, id)
        .ok()
        .and_then(|c| c.stop_signal)
        .and_then(sys::Signal::from_named_raw)
        .unwrap_or(sys::Signal::TERM);
    let _ = sys::kill_process(rpid, first);

    let deadline = std::time::Instant::now() + grace;
    while std::time::Instant::now() < deadline {
        if !state::alive(pid, st.init_start_time) {
            return wait_for_supervisor(&st);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let _ = sys::kill_process(rpid, sys::Signal::KILL);
    wait_for_supervisor(&st)
}

/// Wait for the supervisor to record the exit, so `ps` right after `stop`
/// shows the truth rather than a stale `running`.
fn wait_for_supervisor(st: &State) -> Result<(), Error> {
    let Some(sup) = st.supervisor_pid else {
        return Ok(());
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if !state::alive(sup, st.supervisor_start_time) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Ok(())
}

/// Remove a container's directory.
///
/// Refuses a running container rather than orphaning its supervisor.
pub fn remove(paths: &Paths, id: &str, force: bool) -> Result<(), Error> {
    crate::events::record(paths, "remove", id, serde_json::json!({ "force": force }));
    // Before the lock, before the status check, before anything is
    // deleted. A container in restart backoff is NOT running, so the
    // `force` path below never calls `stop` for it and never records
    // one - and its supervisor, waking up to a directory we are about
    // to delete, would restart it. The sentinel goes with the
    // directory, so the loop also checks that the directory is there.
    let _ = std::fs::write(stop_sentinel(paths, id), b"");
    let _lock = Lock::acquire(&paths.lock_file(id))?;
    if let Ok(st) = State::load(paths, id) {
        let observed = st.observed_status();
        if matches!(observed, Status::Running | Status::Created) {
            if !force {
                return Err(Error::Io(std::io::Error::other(format!(
                    "container {id} is {observed}; stop it first, or pass --force"
                ))));
            }
            stop(paths, id, std::time::Duration::from_secs(5))?;
        }
    }
    // The writable layer lives outside the state directory, so removing
    // the container has to remove it too or every `rm` leaks a tree.
    if let Ok(cfg) = Config::load(paths, id) {
        if let Some(d) = &cfg.overlay_dir {
            let _ = std::fs::remove_dir_all(d);
        }
        // The one case RAII cannot reach: a supervisor killed with
        // SIGKILL runs no destructor, so its rules outlive it. They are
        // idempotent to remove, so sweep them here rather than leave a
        // DNAT pointing at an address the next container will be handed.
        unpublish_ports(&cfg.ports);
    }
    drop(_lock);
    std::fs::remove_dir_all(paths.dir(id))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_at_its_limit_is_put_aside_and_only_so_many_are_kept() {
        let d = std::env::temp_dir().join(format!("rustainer-logrot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("out.log");
        let mut log = StampedLog::open(&p, (Some(4), 3)).unwrap();
        for chunk in ["aaaa", "bbbb", "cccc", "dd"] {
            log.write_all(chunk.as_bytes()).unwrap();
        }
        let read = |s: &str| std::fs::read_to_string(beside(&p, s)).unwrap_or_default();
        assert_eq!(
            (read(""), read(".1"), read(".2")),
            ("dd".into(), "cccc".into(), "bbbb".into())
        );
        assert!(
            !beside(&p, ".3").exists(),
            "three kept, counting the one being written"
        );
        assert!(read(".1.idx").starts_with("0 "), "its times went with it");
        // One kept: nowhere to put the old one.
        let q = d.join("one.log");
        let mut log = StampedLog::open(&q, (Some(4), 1)).unwrap();
        log.write_all(b"aaaa").unwrap();
        log.write_all(b"b").unwrap();
        assert_eq!(std::fs::read_to_string(&q).unwrap(), "b");
        assert!(!beside(&q, ".1").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_handshake_round_trips() {
        assert_eq!(decode_handshake(&handshake_ok(4321)), Some(Ok(4321)));
        assert_eq!(
            decode_handshake(&[HANDSHAKE_ERR, 0, 0, 0, 0]),
            Some(Err(()))
        );
        assert_eq!(decode_handshake(&[9, 0, 0, 0, 0]), None);
        assert_eq!(decode_handshake(&[1, 2]), None, "short record");
    }

    #[test]
    fn a_config_round_trips_and_picks_its_namespaces() {
        let paths = Paths::new(std::env::temp_dir().join("rustainer-cfg-test"));
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("rustainer-cfg-test"));
        paths.ensure_root().unwrap();
        std::fs::create_dir_all(paths.dir("c1")).unwrap();

        let mut c = Config {
            id: "c1".into(),
            exe: "/bin/sh".into(),
            argv: vec!["sh".into()],
            envp: vec!["PATH=/bin".into()],
            hostname: "box".into(),
            network: None,
            restart: RestartPolicy::No,
            restart_max: None,
            tty: false,
            stdin_open: false,
            volumes: Vec::new(),
            peers: Vec::new(),
            aliases: Vec::new(),
            extra_networks: Vec::new(),
            stack: None,
            service: None,
            rootfs: None,
            memory: None,
            cpus: None,
            pids: None,
            privileged: false,
            capabilities: None,
            user: None,
            seccomp: None,
            seccomp_unconfined: false,
            workdir: None,
            layers: Vec::new(),
            read_only: false,
            overlay_dir: None,
            private_net: false,
            host_pid: false,
            host_ipc: false,
            fake_ids: false,
            join_net: None,
            join_ipc: None,
            stop_signal: None,
            memory_reservation: None,
            cpu_shares: None,
            dns: Vec::new(),
            dns_search: Vec::new(),
            dns_options: Vec::new(),
            init: false,
            log_max_size: None,
            log_max_files: None,
            oom_score_adj: None,
            sysctls: Vec::new(),
            rlimits: Vec::new(),
            bridge: false,
            ip: None,
            ports: Vec::new(),
            userns: false,
        };
        c.store(&paths).unwrap();
        let back = Config::load(&paths, "c1").unwrap();
        assert_eq!(back.exe, "/bin/sh");
        assert!(!back.to_spec().namespaces.mount, "no rootfs: no mount ns");

        c.rootfs = Some("/tmp".into());
        assert!(
            c.to_spec().namespaces.mount,
            "a rootfs without a mount namespace would pivot the host's root"
        );
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("rustainer-cfg-test"));
    }
}
