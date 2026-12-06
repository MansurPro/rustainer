//! `exec`: a second process inside a container that already exists.
//!
//! Everything else in this crate *creates* namespaces. This module is the
//! only one that *joins* them, and the asymmetry between those two verbs is
//! the whole content of the module:
//!
//! - **`clone3` takes a flag word; `setns(2)` takes one descriptor at a
//!   time.** There is no atomic "join these seven". A failure half way
//!   through leaves the caller in a mixture, which is why the caller here is
//!   a process we are willing to throw away.
//! - **`setns(CLONE_NEWPID)` does not move the caller.** It sets where the
//!   caller's *next child* is created. Joining a pid namespace is therefore
//!   `setns` **then fork**, and the fork is not an implementation detail —
//!   it is the join.
//! - **`setns(CLONE_NEWUSER)` and `setns(CLONE_NEWNS)` refuse a
//!   multi-threaded caller** with `EINVAL`. The no-async rule this project
//!   adopted for `clone3`'s sake (RND.md §15.6) is what makes `exec`
//!   possible at all; a runtime with a thread pool would have had to
//!   re-exec a helper here.
//!
//! The split of who joins what is forced, not stylistic:
//!
//! | Namespace | Joined by | Why not the other one |
//! |---|---|---|
//! | `user` | parent | Everything below needs the capabilities it confers |
//! | `pid` | parent | The caller is never moved; only its next child is |
//! | `ipc`, `uts`, `net` | child | Nothing in the parent needs them |
//! | `mnt` | child | `setns` repoints the caller's root and cwd, and the parent still has to read `/proc/self/stat` |
//!
//! That last row is the one that bites. [`crate::spawn`] checks the
//! single-thread invariant by reading `/proc/self/stat`. Join the container's
//! mount namespace in the parent and `/proc` becomes the container's — mounted
//! against the container's pid namespace, which the parent is not in — so
//! `/proc/self` resolves to nothing and the check fails `ENOENT` while
//! reporting a thread-count problem. The parent keeps its own filesystem
//! view; the child joins last, immediately before it stops needing one.

use crate::state::{Paths, State, Status};
use crate::supervise::{Config, Error};
use crate::{Attach, Exit, Namespaces, Spec, cgroup, security::UserSpec, sys};

/// What to run inside the container, and as whom.
#[derive(Default)]
pub struct Request {
    /// `argv[0]` is the program, resolved inside the container.
    pub argv: Vec<String>,
    /// `KEY=VALUE` entries that win over the container's own.
    pub env: Vec<String>,
    /// Defaults to the container's working directory, then to `/`.
    pub workdir: Option<String>,
    /// `user[:group]`, either side a name or a number. Defaults to the
    /// user the container itself runs as.
    ///
    /// Unparsed on purpose: a name can only be resolved against the
    /// container's own `/etc/passwd`, and the CLI does not know which
    /// container this is for until we do.
    pub user: Option<String>,
    /// Descriptors for 0, 1 and 2. `None` inherits the caller's, which is
    /// what a plain `exec` wants; a pty slave goes here for `exec -t`.
    pub stdio: Option<crate::child::Stdio>,
    /// `stdio` is a pty slave and the command should take it as its
    /// controlling terminal.
    pub tty: bool,
    /// The other end of that pty. Held here rather than by the caller so
    /// that the relay and the wait happen in the one place that knows
    /// when the child has been released.
    pub master: Option<sys::OwnedFd>,
}

/// The PATH searched when the container declares none.
///
/// Searched through `/proc/<init>/root`, which is the one view that is
/// correct here. A container's root is an overlay mounted *inside its own
/// mount namespace*, so the merged directory has no pathname on the host,
/// and searching the image's layers on disk would miss everything the
/// container has written since it started.
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Make this process see container `id`'s filesystem as its own: join
/// its user namespace, if it has one, and then its mount namespace,
/// which leaves the root and the working directory at the container's
/// root. Every path opened afterwards is resolved there - a symlink in
/// the container that points at `/etc` points at the container's, which
/// is the whole reason to copy files this way and not through
/// `/proc/<pid>/root` from outside.
///
/// For a process with one thread and nothing else to do: there is no
/// way back out.
pub fn enter_filesystem(paths: &Paths, id: &str) -> Result<(), Error> {
    let state = State::load(paths, id)?;
    let observed = state.observed_status();
    let init = match (observed, state.init_pid) {
        (Status::Running, Some(pid)) => pid,
        _ => {
            return Err(Error::NotRunning {
                id: id.to_owned(),
                status: observed.as_oci(),
            });
        }
    };
    let ns = Config::load(paths, id)?.to_spec().namespaces;
    for (name, fd) in open_namespaces(init, [("user", ns.user), ("mnt", ns.mount)])? {
        sys::setns(&fd, 0).map_err(|source| Error::JoinNamespace { ns: name, source })?;
    }
    Ok(())
}

/// Run `req` inside container `id` and wait for it.
pub fn exec(paths: &Paths, id: &str, req: &mut Request) -> Result<Exit, Error> {
    if req.argv.is_empty() {
        return Err(Error::Io(std::io::Error::other("no command given")));
    }

    let state = State::load(paths, id)?;
    let observed = state.observed_status();
    let init = match (observed, state.init_pid) {
        (Status::Running, Some(pid)) => pid,
        _ => {
            return Err(Error::NotRunning {
                id: id.to_owned(),
                status: observed.as_oci(),
            });
        }
    };

    let mut config = Config::load(paths, id)?;
    if let Some(u) = &req.user {
        // Resolved against the container's LIVE /etc/passwd, not the
        // image's: a container that has added a user since it started has
        // one, and the file is right there behind /proc/<init>/root.
        let root = format!("/proc/{init}/root");
        let read = |rel: &str| std::fs::read_to_string(format!("{root}/{rel}")).unwrap_or_default();
        config.user = Some(
            UserSpec::parse_with_passwd(u, &read("etc/passwd"), &read("etc/group"))
                .map_err(|e| Error::Io(std::io::Error::other(format!("--user: {e}"))))?,
        );
    }
    // Asked and answered here, where the answer is a sentence. Deeper in,
    // it is `setresuid` returning EINVAL from a process that can no longer
    // allocate a message, reported as step 9 of a child that failed.
    if let Some(u) = &config.user
        && let Some(why) = u.unmapped_in(init)
    {
        return Err(Error::Io(std::io::Error::other(why)));
    }

    // Everything that needs the host's filesystem view happens here, above
    // the first `setns`. After the joins this process can still read its own
    // `/proc`, but `/sys/fs/cgroup` and the state directory are gone.
    let exe = resolve(init, &req.argv[0], &config.envp)?;
    let security = config.security()?;
    // Only a cgroup this caller may put a process in. An unprivileged
    // user without a delegated subtree runs the container in whatever
    // cgroup their own session has, which is root's to write: asking
    // `clone3` to place the command there fails with EACCES, and that
    // was every `exec` - and so every healthcheck - for such a user.
    // The command then starts in the caller's cgroup, which without
    // delegation is the same one the container is in.
    let cgroup_fd = cgroup::open_existing(init).filter(|fd| {
        rustix::fs::accessat(
            fd,
            c"cgroup.procs",
            rustix::fs::Access::WRITE_OK,
            rustix::fs::AtFlags::EACCESS,
        )
        .is_ok()
    });

    let ns = config.to_spec().namespaces;
    // Opened before any join, for the same reason: `/proc/<init>/ns/*` is
    // reachable now and the descriptors stay valid afterwards.
    let parent_fds = open_namespaces(init, [("user", ns.user), ("pid", ns.pid)])?;
    let child_fds = open_namespaces(
        init,
        [
            // One the container made, or one it was let into: either
            // way it is where the container's processes are, and a
            // command run "in the container" that stayed in the
            // host's network would not be.
            ("ipc", ns.ipc || config.join_ipc.is_some()),
            ("uts", ns.uts),
            ("net", ns.net || config.join_net.is_some()),
            // Last. See the module comment.
            ("mnt", ns.mount),
        ],
    )?;

    for (name, fd) in &parent_fds {
        sys::setns(fd, 0).map_err(|source| Error::JoinNamespace { ns: name, source })?;
    }

    let envp = merge_env(&config.envp, &req.env);

    // The container's `--ulimit`s, taken on by this process so that the
    // command inherits them: a limit that a shell opened with `exec`
    // does not have is not a limit on the container. Best effort,
    // because raising one needs a privilege this caller may lack where
    // the supervisor had it.
    for &(resource, soft, hard) in &config.rlimits {
        let _ = sys::setrlimit(resource, soft, hard);
    }

    let spec = Spec {
        init: false,
        exe: exe.into(),
        argv: req.argv.iter().map(Into::into).collect(),
        envp: envp.into_iter().map(Into::into).collect(),
        hostname: None,
        // Always set, never left to chance: a child that does not `chdir`
        // keeps the directory the CLI was run in, which is a live reference
        // into the host filesystem from inside the container. The kernel
        // happens to close that hole for us — `setns(CLONE_NEWNS)` calls
        // `set_fs_pwd` — but relying on a side effect of the join for a
        // containment property is not a thing to do twice.
        workdir: Some(
            req.workdir
                .clone()
                .or_else(|| config.workdir.clone())
                .unwrap_or_else(|| "/".to_owned())
                .into(),
        ),
        net_messages: Vec::new(),
        // Nothing is created. Every namespace this process ends up in, it
        // was let into.
        namespaces: Namespaces::default(),
    };

    let mut spawned = crate::spawn(
        &spec,
        None,
        Attach {
            security: Some(security),
            // `None`, so the command inherits the terminal the CLI was
            // given, unless the caller asked for a pty of its own.
            stdio: req.stdio.take(),
            tty: req.tty,
            exec_fifo: None,
            cgroup_fd: cgroup_fd.as_ref(),
            join: child_fds.into_iter().map(|(_, fd)| fd).collect(),
        },
    )?;

    // There is nothing for the parent to do between the clone and the
    // go-ahead: no uid map to write (we created no user namespace) and no
    // cgroup to join (`CLONE_INTO_CGROUP` did it). The rendezvous still
    // happens, because the child waits on it unconditionally.
    spawned.release();
    let failure = spawned.start_failure();
    // With a pty, the caller's terminal and the container's are two ends
    // of one device and somebody has to carry bytes between them. The
    // loop ends when the master reports EOF, which is when the last
    // descriptor on the slave closes - which is why every copy of the
    // slave this process held is already gone by now.
    if let Some(master) = &req.master {
        crate::pty::relay(master, 0, 1, |_| {});
    }
    let status = crate::reap_pid(spawned.pid);
    if let Some(e) = failure {
        return Err(e.into());
    }
    Ok(status?)
}

/// The container's environment, with the caller's entries replacing rather
/// than shadowing.
///
/// Prepending the caller's entries would also "work" — `getenv(3)` returns
/// the first match — but only by accident of glibc's implementation, and
/// `env` inside the container would print the variable twice, which is how
/// an operator debugging a container concludes the engine is broken.
pub fn merge_env(container: &[String], extra: &[String]) -> Vec<String> {
    let key = |e: &str| e.split('=').next().unwrap_or("").to_owned();
    let overridden: Vec<String> = extra.iter().map(|e| key(e)).collect();
    let mut out: Vec<String> = container
        .iter()
        .filter(|e| !overridden.contains(&key(e)))
        .cloned()
        .collect();
    out.extend(extra.iter().cloned());
    out
}

/// Open `/proc/<pid>/ns/<name>` for each namespace that is wanted.
fn open_namespaces<const N: usize>(
    pid: i32,
    wanted: [(&'static str, bool); N],
) -> Result<Vec<(&'static str, sys::OwnedFd)>, Error> {
    let mut out = Vec::new();
    for (name, yes) in wanted {
        if !yes {
            continue;
        }
        let path = std::ffi::CString::new(format!("/proc/{pid}/ns/{name}"))
            .map_err(|_| Error::Io(std::io::Error::other("nul in a proc path")))?;
        let fd = sys::open_namespace(&path)
            .map_err(|source| Error::JoinNamespace { ns: name, source })?;
        out.push((name, fd));
    }
    Ok(out)
}

/// Find the command inside the running container.
fn resolve(init: i32, cmd: &str, envp: &[String]) -> Result<String, Error> {
    if cmd.starts_with('/') {
        return Ok(cmd.to_owned());
    }
    if cmd.contains('/') {
        return Err(Error::NotFoundInContainer {
            cmd: cmd.to_owned(),
        });
    }
    // The container's own PATH. An image that puts its toolchain somewhere
    // unusual - `golang` uses /usr/local/go/bin - says so in its config,
    // and `exec` has to read the same answer `run` does.
    let path = envp
        .iter()
        .find_map(|e| e.strip_prefix("PATH="))
        .unwrap_or(DEFAULT_PATH);
    for dir in path.split(':').filter(|d| !d.is_empty()) {
        // `symlink_metadata`, not `is_file`: in a real image `/bin/sh` is a
        // symlink to `/bin/busybox`, whose absolute target only resolves
        // inside the container. Following it from here looks for the host's
        // busybox and concludes the command does not exist.
        if std::fs::symlink_metadata(format!("/proc/{init}/root{dir}/{cmd}")).is_ok() {
            return Ok(format!("{}/{cmd}", dir.trim_end_matches('/')));
        }
    }
    Err(Error::NotFoundInContainer {
        cmd: cmd.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_override_replaces_rather_than_shadows() {
        let out = merge_env(
            &["PATH=/bin".into(), "HOME=/root".into()],
            &["PATH=/zzz".into(), "NEW=1".into()],
        );
        assert_eq!(out, vec!["HOME=/root", "PATH=/zzz", "NEW=1"]);
        assert_eq!(out.iter().filter(|e| e.starts_with("PATH=")).count(), 1);
    }

    #[test]
    fn a_bare_name_with_no_equals_still_has_a_key() {
        // `env -u`-shaped input, and entries the image config may carry.
        let out = merge_env(&["TERM".into()], &["TERM=xterm".into()]);
        assert_eq!(out, vec!["TERM=xterm"]);
    }

    #[test]
    fn an_absolute_command_is_taken_as_given() {
        // No /proc read: the early return happens before any lookup, which
        // is what lets `exec <id> /bin/sh` work in a container whose
        // /proc is not mounted.
        assert_eq!(resolve(1, "/bin/sh", &[]).unwrap(), "/bin/sh");
    }

    #[test]
    fn a_relative_path_is_refused_rather_than_searched() {
        // `exec <id> ./configure` must not silently become /bin/./configure.
        assert!(matches!(
            resolve(1, "./configure", &[]),
            Err(Error::NotFoundInContainer { .. })
        ));
    }
}
