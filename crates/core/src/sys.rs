//! The one module in this crate that names a syscall.
//!
//! Everything else goes through here, so the whole `rustix` dependency is
//! replaceable by editing one file (RND.md §15.1.5). The hand-written `libc`
//! surface is deliberately tiny and listed in full below; if it grows, the
//! list grows with it in the same commit.
//!
//! # The hand-written surface
//!
//! | Call | Why `rustix` declines it |
//! |---|---|
//! | `clone3` | `not_implemented::libc_internals` |
//! | `execve` | `not_implemented::quite_yet` |
//! | `_exit` | `not_implemented::quite_yet` |
//! | `mount_setattr` | `not_implemented::yet` |
//! | `sigprocmask` | `not_implemented::libc_internals` |
//! | `signalfd` | not wrapped |
//! | `seccomp` | not wrapped |
//!
//! Everything else in the create path — `sethostname`, `pipe2`, `read`,
//! `write`, `waitpid` — `rustix` provides, and `rustix`'s versions issue the
//! raw syscall rather than calling through glibc's wrappers. That matters
//! more than it looks: glibc routes the whole `set*id` family through
//! `__nptl_setxid`, which takes a lock and futex-waits for threads that do
//! not exist in a `clone3` child, hanging it forever (RND.md §15.1.1).

use core::ffi::{CStr, c_char};

use rustix::io::Errno;

// ---------------------------------------------------------------------------
// Kernel constants
// ---------------------------------------------------------------------------

// linux/sched.h. These are defined here rather than imported, because a flags
// constant that silently truncates is the worst available failure shape: it
// type-checks, compiles, runs, returns success, and does the wrong thing with
// no diagnostic anywhere.
//
// Specifically, do NOT use `libc::CLONE_INTO_CGROUP`. It is typed `c_int` on
// every glibc target, its value is 2^33, and the deny-by-default
// `overflowing_literals` lint is suppressed in place with `#[allow]` - so it
// compiles and evaluates to **0**. `clone3` then succeeds, returns a pid, and
// the child lands in the *parent's* cgroup with every limit silently
// inapplicable. It does not exist at all on musl. (libc 0.2.191, issue #3584,
// fixed only on `main` in e9abac9ac2. RND.md §15.3.)
// Not every one of these is used yet. They are defined together anyway,
// because the whole point is that the right constant is already here when a
// later stage reaches for it - the failure this guards against is someone
// typing `libc::CLONE_INTO_CGROUP` at stage 4 and getting a silent zero.
#[allow(dead_code)]
pub const CLONE_NEWNS: u64 = 0x0002_0000;
#[allow(dead_code)]
pub const CLONE_NEWCGROUP: u64 = 0x0200_0000;
#[allow(dead_code)]
pub const CLONE_NEWUTS: u64 = 0x0400_0000;
#[allow(dead_code)]
pub const CLONE_NEWIPC: u64 = 0x0800_0000;
#[allow(dead_code)]
pub const CLONE_NEWUSER: u64 = 0x1000_0000;
#[allow(dead_code)]
pub const CLONE_NEWPID: u64 = 0x2000_0000;
#[allow(dead_code)]
pub const CLONE_NEWNET: u64 = 0x4000_0000;
#[allow(dead_code)]
pub const CLONE_PIDFD: u64 = 0x0000_1000;
#[allow(dead_code)]
pub const CLONE_CLEAR_SIGHAND: u64 = 1 << 32;
#[allow(dead_code)]
pub const CLONE_INTO_CGROUP: u64 = 1 << 33;

/// `clone3` reports the kernel's `struct clone_args` size back to us at
/// compile time. The kernel asserts `sizeof(struct clone_args) ==
/// CLONE_ARGS_SIZE_VER2` (`linux@v6.11/kernel/fork.c:2937`); if `libc` ever
/// disagrees, the size argument we pass is wrong and this build should fail
/// rather than hand the kernel a struct it will misread.
const _: () = assert!(core::mem::size_of::<libc::clone_args>() == 88);

// ---------------------------------------------------------------------------
// clone3
// ---------------------------------------------------------------------------

/// What `clone3` returned, from the point of view of whoever is asking.
///
/// This is an enum rather than a `pid_t` because the raw call returns *in two
/// processes* and a bare integer makes that too easy to forget.
pub enum Cloned {
    /// We are the parent. The child's pid in our pid namespace.
    Parent(libc::pid_t),
    /// We are the child. Nothing in this process may allocate, log, take a
    /// lock, or panic until `execve` — see [`crate::child`].
    Child,
}

/// Create a child process with `clone3`.
///
/// # Safety
///
/// The caller must have verified that this process is single-threaded
/// ([`thread_count`]) and must have flushed stdio. On the child branch the
/// caller must reach `execve` or `_exit` without allocating.
pub unsafe fn clone3(args: &libc::clone_args) -> Result<Cloned, Errno> {
    // The exit signal goes in `args.exit_signal`, never ORed into the flags
    // word - that is `clone(2)`'s legacy convention and `clone3` rejects it.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_clone3,
            args as *const libc::clone_args,
            core::mem::size_of::<libc::clone_args>(),
        )
    };
    match rc {
        0 => Ok(Cloned::Child),
        n if n > 0 => Ok(Cloned::Parent(n as libc::pid_t)),
        _ => Err(last_errno()),
    }
}

/// Build a zeroed `clone_args`.
///
/// Zero-initialised, never `MaybeUninit::uninit()`. The kernel's
/// size-versioning rule (`copy_struct_from_user`) checks the tail of a
/// larger-than-known struct for zero and returns `-E2BIG` otherwise — and on
/// a 5.5-vintage kernel a partially filled struct is *accepted and
/// interpreted*, which is worse (RND.md §15.2).
pub fn clone_args_zeroed() -> libc::clone_args {
    // SAFETY: `clone_args` is a `#[repr(C)]` struct of eleven integers, for
    // which the all-zero bit pattern is valid and is what the kernel expects
    // for "field not supplied".
    unsafe { core::mem::zeroed() }
}

// ---------------------------------------------------------------------------
// The two calls that end the child
// ---------------------------------------------------------------------------

/// Replace this process image.
///
/// Returns only on failure, and then only the errno — building an
/// `io::Error` here would allocate.
///
/// # Safety
///
/// `path`, `argv` and `envp` must be valid, NUL-terminated, and `argv`/`envp`
/// must themselves be NULL-terminated arrays that outlive the call.
pub unsafe fn execve(
    path: *const c_char,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> Errno {
    unsafe { libc::execve(path, argv, envp) };
    last_errno()
}

/// Leave immediately, running no destructors, no atexit handlers and no
/// buffered-stream flush.
///
/// `std::process::exit` is wrong here: it runs libc's exit handlers, which
/// would flush stdio buffers the child inherited from the parent and emit
/// their contents a second time.
pub fn exit_immediately(code: i32) -> ! {
    unsafe { libc::_exit(code) }
}

pub fn last_errno() -> Errno {
    Errno::from_raw_os_error(unsafe { *libc::__errno_location() })
}

// ---------------------------------------------------------------------------
// The single-thread invariant
// ---------------------------------------------------------------------------

/// How many threads this process has.
///
/// This is the detector for the invariant the whole design rests on: **the
/// process that calls `clone3` must never have had a second thread.** A raw
/// `clone` is more dangerous than `fork()`, not less — `fork(3)` runs
/// `__malloc_fork_lock_parent`, `fresetlockfiles`, `_IO_list_resetlock` and
/// `reclaim_stacks` to make the child survivable, and a raw `clone3` runs
/// none of it. The child inherits every lock in whatever state it was in
/// (RND.md §15.4.1).
///
/// Field 20 of `/proc/self/stat`, counting from the field after `comm`.
/// Split after the **last** `)`, because a process can be named `foo) 0 R`.
pub fn thread_count() -> Result<u64, Errno> {
    let stat = read_small(c"/proc/self/stat")?;
    let stat = core::str::from_utf8(&stat).map_err(|_| Errno::INVAL)?;
    parse_num_threads(stat).ok_or(Errno::INVAL)
}

/// Field 20 of a `/proc/<pid>/stat` line, counting from the field after
/// `comm`.
///
/// Split after the **last** `)`, never the first: `comm` is the executable
/// name, it is attacker-influenced, and a process named `foo) 0 R 1` shifts
/// every field after it if you split on the first one.
fn parse_num_threads(stat: &str) -> Option<u64> {
    let tail = stat.rsplit_once(')')?.1;
    // After `)`: state, ppid, pgrp, session, tty_nr, tpgid, flags, minflt,
    // cminflt, majflt, cmajflt, utime, stime, cutime, cstime, priority,
    // nice, num_threads. That is index 17 zero-based.
    tail.split_ascii_whitespace().nth(17)?.parse().ok()
}

fn read_small(path: &core::ffi::CStr) -> Result<Vec<u8>, Errno> {
    use rustix::fs::{Mode, OFlags, open};
    let fd = open(path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())?;
    let mut buf = vec![0u8; 1024];
    let n = rustix::io::read(&fd, &mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

// ---------------------------------------------------------------------------
// Thin re-exports, so no other module imports `rustix` directly
// ---------------------------------------------------------------------------

pub use rustix::io::{Errno as Error, read, write};
pub use rustix::pipe::{PipeFlags, pipe, pipe_with};
pub use rustix::process::{Pid, WaitOptions, waitpid};
pub use rustix::system::sethostname;
pub use std::os::fd::{AsRawFd, OwnedFd};

// ---------------------------------------------------------------------------
// Filesystem and mount surface
//
// Thin wrappers so no module but this one imports `rustix`. Each takes a
// pre-built `&CStr`, which makes rustix's `path::Arg` the identity function -
// no copy, no allocation, safe to call from the child (RND.md 15.4.3).
// ---------------------------------------------------------------------------

pub use rustix::mount::{
    FsMountFlags, FsOpenFlags, MountAttrFlags, MountFlags, MountPropagationFlags, MoveMountFlags,
    fsconfig_create, fsconfig_set_flag, fsconfig_set_string, fsmount, fsopen, move_mount,
};

/// The kernel's own ceiling on an overlay stack.
///
/// `OVL_MAX_STACK` in `fs/overlayfs/params.h`, enforced per `lowerdir+`
/// call. Checked before the syscall so the error names the limit rather
/// than arriving as a bare EINVAL.
pub const OVL_MAX_STACK: usize = 500;

/// `MS_SLAVE`.
///
/// rustix calls this `DOWNSTREAM`, which is the kernel's own term for the
/// relationship but not the name anyone searching for `MS_SLAVE` will try.
/// Aliased here so call sites read like `mount(8)` and `mount_namespaces(7)`.
pub const MS_SLAVE: MountPropagationFlags = MountPropagationFlags::DOWNSTREAM;
use rustix::mount::{UnmountFlags, mount_bind_recursive, mount_change as rmount_change};

pub fn mount(
    source: &CStr,
    target: &CStr,
    fstype: &CStr,
    flags: MountFlags,
    data: Option<&CStr>,
) -> Result<(), Errno> {
    rustix::mount::mount(source, target, fstype, flags, data)
}

pub fn mount_bind(source: &CStr, target: &CStr) -> Result<(), Errno> {
    rustix::mount::mount_bind(source, target)
}

pub fn mount_recursive_bind(source: &CStr, target: &CStr) -> Result<(), Errno> {
    mount_bind_recursive(source, target)
}

pub fn mount_change(target: &CStr, flags: MountPropagationFlags) -> Result<(), Errno> {
    rmount_change(target, flags)
}

// linux/mount.h. Defined here for the same reason as the clone flags: these
// are load-bearing and a binding crate is free to get their width wrong.
const MOUNT_ATTR_RDONLY: u64 = 0x0000_0001;
const MOUNT_ATTR_NOSUID: u64 = 0x0000_0002;
const MOUNT_ATTR_NODEV: u64 = 0x0000_0004;
const MOUNT_ATTR_NOEXEC: u64 = 0x0000_0008;
const AT_RECURSIVE: i32 = 0x8000;

/// `struct mount_attr` — exactly 32 bytes, four `__u64` fields.
#[repr(C)]
#[derive(Default)]
struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

/// Apply read-only, nosuid, nodev and noexec to a mount **and everything
/// beneath it**, atomically.
///
/// This is why `mount_setattr` is in the hand-written surface. A recursive
/// bind followed by a read-only *remount* changes only the top mount, so
/// every submount arrives writable; and the obvious alternative - a
/// non-recursive bind, so there are no submounts to miss - is refused with
/// `EINVAL` inside a user namespace, because it would reveal directory
/// contents that a locked submount is hiding. `AT_RECURSIVE` is the only
/// option that is both complete and permitted (RND.md 4 step 29, 15.2).
///
/// Kernel 5.12 and later; the project floor is higher.
pub fn mount_setattr_recursive_readonly(path: &CStr) -> Result<(), Errno> {
    mount_setattr_recursive(
        path,
        MOUNT_ATTR_RDONLY | MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV | MOUNT_ATTR_NOEXEC,
    )
}

/// Read-only and nothing else: what `-v src:dst:ro` asks for. The
/// stricter set above is right for `/sys`, and on a volume it made every
/// script and binary in it unrunnable.
pub fn mount_setattr_recursive_rdonly_only(path: &CStr) -> Result<(), Errno> {
    mount_setattr_recursive(path, MOUNT_ATTR_RDONLY)
}

/// Read-only for this one mount and not the ones beneath it: a
/// read-only root, whose volumes and `/dev` stay as they were made.
pub fn mount_setattr_rdonly_this_mount(path: &CStr) -> Result<(), Errno> {
    mount_setattr(path, MOUNT_ATTR_RDONLY, 0)
}

fn mount_setattr_recursive(path: &CStr, attr_set: u64) -> Result<(), Errno> {
    mount_setattr(path, attr_set, AT_RECURSIVE)
}

fn mount_setattr(path: &CStr, attr_set: u64, flags: i32) -> Result<(), Errno> {
    let attr = MountAttr {
        attr_set,
        ..Default::default()
    };
    let rc = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            libc::AT_FDCWD,
            path.as_ptr(),
            flags,
            &attr as *const MountAttr,
            core::mem::size_of::<MountAttr>(),
        )
    };
    if rc < 0 { Err(last_errno()) } else { Ok(()) }
}

const _: () = assert!(core::mem::size_of::<MountAttr>() == 32);

pub fn unmount_detach(target: &CStr) -> Result<(), Errno> {
    rustix::mount::unmount(target, UnmountFlags::DETACH)
}

pub fn mknod_char(target: &CStr, mode: u32, major: u32, minor: u32) -> Result<(), Errno> {
    use rustix::fs::{AtFlags, CWD, FileType, Mode, chmodat, makedev, mknodat};
    let mode = Mode::from_bits_truncate(mode);
    mknodat(
        CWD,
        target,
        FileType::CharacterDevice,
        mode,
        makedev(major, minor),
    )?;
    // mknod's mode is cut down by the umask of whoever typed `run`, and
    // with the usual 022 that made /dev/null read-only to everyone but
    // root: an image that drops to its own user could not redirect to it.
    chmodat(CWD, target, mode, AtFlags::empty())
}

/// `mkdir`, tolerating a directory that already exists.
pub fn mkdir(path: &CStr, mode: u32) -> Result<(), Errno> {
    use rustix::fs::{CWD, Mode, mkdirat};
    match mkdirat(CWD, path, Mode::from_bits_truncate(mode)) {
        Err(Errno::EXIST) => Ok(()),
        other => other,
    }
}

/// Create an empty file if it is not there, for use as a bind-mount target.
pub fn touch(path: &CStr) -> Result<(), Errno> {
    use rustix::fs::{Mode, OFlags, open};
    match open(
        path,
        OFlags::CREATE | OFlags::WRONLY | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o644),
    ) {
        Ok(fd) => {
            drop(fd);
            Ok(())
        }
        Err(Errno::EXIST) => Ok(()),
        Err(e) => Err(e),
    }
}

pub fn symlink(contents: &CStr, link: &CStr) -> Result<(), Errno> {
    rustix::fs::symlink(contents, link)
}

/// `open(path, O_PATH|O_DIRECTORY|O_CLOEXEC)`.
///
/// `O_PATH` is deliberate: we want a reference to the directory, not the
/// ability to read it. The fd on the old root is opened *before* the pivot
/// so the process can `fchdir` back to a root that no longer has a pathname.
pub fn open_path(path: &CStr) -> Result<OwnedFd, Errno> {
    use rustix::fs::{Mode, OFlags, open};
    open(
        path,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

pub fn fchdir(fd: &OwnedFd) -> Result<(), Errno> {
    rustix::process::fchdir(fd)
}

pub fn chdir(path: &CStr) -> Result<(), Errno> {
    rustix::process::chdir(path)
}

pub fn pivot_root(new_root: &CStr, put_old: &CStr) -> Result<(), Errno> {
    rustix::process::pivot_root(new_root, put_old)
}

// ---------------------------------------------------------------------------
// Process supervision
// ---------------------------------------------------------------------------

pub use rustix::event::{PollFd, PollFlags, poll};
pub use rustix::process::{
    PidfdFlags, Signal, kill_process, pidfd_open, set_child_subreaper, setsid,
};

pub fn dup_onto(src: &OwnedFd, target_raw: i32) -> Result<(), Errno> {
    // Not rustix::io::dup2, which wants an OwnedFd for the destination and
    // would close 0/1/2 on drop. The raw call is what we mean: overwrite
    // this descriptor number, and leave the result NOT close-on-exec, which
    // dup2 guarantees and is exactly what stdio must be across execve.
    let rc = unsafe { libc::dup2(src.as_raw_fd(), target_raw) };
    if rc < 0 { Err(last_errno()) } else { Ok(()) }
}

pub fn mkfifo(path: &CStr, mode: u32) -> Result<(), Errno> {
    use rustix::fs::{CWD, Mode, mkfifoat};
    mkfifoat(CWD, path, Mode::from_bits_truncate(mode))
}

/// Write `data` to an existing file: how a sysctl is set.
pub fn write_file(path: &CStr, data: &[u8]) -> Result<(), Errno> {
    let fd = open_write_blocking(path)?;
    rustix::io::write(&fd, data).map(|_| ())
}

/// `setrlimit(2)` on the calling process. A raw resource number, because
/// the caller parsed it from a name and the kernel is the one to say
/// whether it exists.
pub fn setrlimit(resource: u32, soft: u64, hard: u64) -> Result<(), Errno> {
    let lim = libc::rlimit {
        rlim_cur: soft as libc::rlim_t,
        rlim_max: hard as libc::rlim_t,
    };
    // SAFETY: `lim` is a valid rlimit for the duration of the call.
    match unsafe { libc::setrlimit(resource as _, &lim) } {
        0 => Ok(()),
        _ => Err(Errno::from_raw_os_error(
            std::io::Error::last_os_error().raw_os_error().unwrap_or(0),
        )),
    }
}

/// `open(path, O_WRONLY)` — blocks on a FIFO until a reader is present.
pub fn open_write_blocking(path: &CStr) -> Result<OwnedFd, Errno> {
    use rustix::fs::{Mode, OFlags, open};
    open(path, OFlags::WRONLY | OFlags::CLOEXEC, Mode::empty())
}

/// `open(path, O_RDONLY|O_NONBLOCK)`.
///
/// Non-blocking is the whole point: `open(O_RDONLY)` on a FIFO blocks until
/// a writer appears, and doing that while holding the per-container lock
/// wedges every other command on that container if the init process died
/// before it reached the FIFO (RND.md §7.2).
pub fn open_read_nonblocking(path: &CStr) -> Result<OwnedFd, Errno> {
    use rustix::fs::{Mode, OFlags, open};
    open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// An `O_PATH` reference to the FIFO, to be handed to the container init.
///
/// `O_PATH` and not `O_WRONLY`: a real write-open would block right here,
/// before the child is even cloned. The init side turns it back into a
/// writable descriptor through `/proc/self/fd/<n>` after the pivot, which
/// is also why that path has to be built parent-side.
pub fn open_path_file(path: &CStr) -> Result<OwnedFd, Errno> {
    use rustix::fs::{Mode, OFlags, open};
    open(path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty())
}

/// `O_PATH|O_DIRECTORY` on a directory, for `CLONE_INTO_CGROUP`.
///
/// The kernel insists on a directory fd here. A `cgroup.procs` fd is never
/// accepted, by design, so that spawning into a cgroup is conceptualised as
/// an atomic open-and-write using the caller's credentials.
pub fn open_path_dir(path: &CStr) -> Result<OwnedFd, Errno> {
    open_path(path)
}

/// `unshare(CLONE_NEWCGROUP)`.
///
/// Done by the child **after** it has been placed, never as a `clone3` flag.
/// `copy_cgroup_ns()` roots a new cgroup namespace at the **parent's**
/// cgroup, so a child cloned with the flag gets a view anchored above where
/// it actually lives, and `/proc/self/cgroup` inside reads as the
/// supervisor's path rather than `/` (RND.md §4.2).
pub fn unshare_cgroup_namespace() -> Result<(), Errno> {
    let rc = unsafe { libc::unshare(CLONE_NEWCGROUP as i32) };
    if rc < 0 { Err(last_errno()) } else { Ok(()) }
}

/// Open a namespace file for [`setns`].
///
/// **Not `O_PATH`.** `setns(2)` resolves the namespace through the file's
/// `f_op` table, and an `O_PATH` descriptor carries `empty_fops` instead of
/// `ns_file_operations`, so the call fails `EINVAL` with nothing to suggest
/// the descriptor is the problem. Everywhere else in this file `O_PATH` is
/// the right answer for "a reference, not an open file"; here it is not.
pub fn open_namespace(path: &CStr) -> Result<OwnedFd, Errno> {
    use rustix::fs::{Mode, OFlags, open};
    open(path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())
}

/// Join an existing namespace.
///
/// `nstype` is `0` for "whatever this descriptor is", which is what we want:
/// the descriptor came from `/proc/<pid>/ns/<name>`, so its type is already
/// decided and asserting it again only adds a way to be wrong.
///
/// Two properties of this call shape the caller:
///
/// - **`CLONE_NEWPID` does not move the caller.** It sets the namespace that
///   the caller's *next child* is created in, and the caller itself stays
///   where it is. Joining a pid namespace therefore means `setns` followed
///   by a fork, and the forked child is the one inside.
/// - **`CLONE_NEWUSER` and `CLONE_NEWNS` require a single-threaded caller**,
///   `EINVAL` otherwise. The no-async rule this project enforces for
///   `clone3` (§15.6) is what makes `exec` possible at all.
pub fn setns(fd: &OwnedFd, nstype: i32) -> Result<(), Errno> {
    let rc = unsafe { libc::setns(fd.as_raw_fd(), nstype) };
    if rc < 0 { Err(last_errno()) } else { Ok(()) }
}

/// Name this process, as `ps`, `top` and `/proc/<pid>/comm` report it.
///
/// Needed because of the CVE-2019-5736 seal. The supervisor is started by
/// executing `/proc/self/exe` - a path, not a name - so the kernel takes
/// the final component and every supervisor in `ps` is called **`exe`**.
/// An operator looking at a loaded machine sees a column of processes
/// named `exe` with no indication of what they are, and a monitoring rule
/// written against the binary's name matches nothing.
///
/// Truncated by the kernel at 15 bytes plus a NUL, silently.
pub fn set_process_name(name: &str) -> Result<(), Errno> {
    let mut buf = [0u8; 16];
    let n = name.len().min(15);
    buf[..n].copy_from_slice(&name.as_bytes()[..n]);
    let rc = unsafe {
        libc::prctl(
            libc::PR_SET_NAME,
            buf.as_ptr() as usize,
            0usize,
            0usize,
            0usize,
        )
    };
    if rc < 0 { Err(last_errno()) } else { Ok(()) }
}

pub fn open_devnull() -> Result<OwnedFd, Errno> {
    use rustix::fs::{Mode, OFlags, open};
    open(c"/dev/null", OFlags::RDWR | OFlags::CLOEXEC, Mode::empty())
}

// --- signals, without handlers ---------------------------------------------
//
// We never install a signal handler. A handler runs on an arbitrary thread
// at an arbitrary point and may only call async-signal-safe functions, which
// is the same constraint as the post-clone window and just as easy to
// violate. Blocking the signals and reading them as bytes from a descriptor
// turns them into ordinary poll-able events instead.

/// Block these signals in the calling thread, so they queue rather than act.
///
/// Must happen **before** the signalfd is created, or a signal delivered in
/// between takes its default action - which for SIGINT and SIGTERM is to
/// kill us.
pub fn block_signals(signals: &[i32]) -> Result<(), Errno> {
    unsafe {
        let mut set: libc::sigset_t = core::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in signals {
            libc::sigaddset(&mut set, *s);
        }
        if libc::sigprocmask(libc::SIG_BLOCK, &set, core::ptr::null_mut()) < 0 {
            return Err(last_errno());
        }
    }
    Ok(())
}

pub fn signalfd(signals: &[i32]) -> Result<OwnedFd, Errno> {
    use std::os::fd::FromRawFd;
    unsafe {
        let mut set: libc::sigset_t = core::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in signals {
            libc::sigaddset(&mut set, *s);
        }
        let fd = libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
        if fd < 0 {
            return Err(last_errno());
        }
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

/// Read one queued signal number, or `None` if the descriptor is drained.
pub fn read_signal(fd: &OwnedFd) -> Result<Option<i32>, Errno> {
    // `struct signalfd_siginfo` is 128 bytes and `ssi_signo` is its first
    // `__u32`. We need nothing else from it.
    let mut buf = [0u8; 128];
    match read(fd, &mut buf) {
        Ok(128) => Ok(Some(
            u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as i32
        )),
        Ok(_) => Ok(None),
        Err(Errno::AGAIN) | Err(Errno::INTR) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `seccomp(SECCOMP_SET_MODE_FILTER, 0, &prog)`.
///
/// Installed by us rather than by the crate that compiled the program, so
/// the child's third-party code surface stays at zero. The compile step
/// allocates a `Vec<sock_filter>`, which is legal in the parent and
/// forbidden here; this call only reads it.
///
/// # Safety
///
/// `prog` must remain valid for the duration of the call, and the caller
/// must already have `no_new_privs` set or `CAP_SYS_ADMIN` - otherwise the
/// kernel returns `EACCES`.
pub unsafe fn install_seccomp(prog: &[libc::sock_filter]) -> Result<(), Errno> {
    const SECCOMP_SET_MODE_FILTER: u32 = 1;
    let fprog = libc::sock_fprog {
        len: prog.len() as u16,
        filter: prog.as_ptr() as *mut libc::sock_filter,
    };
    let rc = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            SECCOMP_SET_MODE_FILTER,
            0,
            &fprog as *const libc::sock_fprog,
        )
    };
    if rc < 0 { Err(last_errno()) } else { Ok(()) }
}

// ---------------------------------------------------------------------------
// Networking
// ---------------------------------------------------------------------------

/// Bring `lo` up in the current network namespace.
///
/// A new network namespace contains exactly one device - `lo` - and it is
/// **DOWN**, with no `127.0.0.1` address. The address is installed by the
/// kernel in response to the device coming up, not at creation, so a
/// container that never does this has no loopback at all. An enormous
/// amount of software binds a local listener for its own IPC and fails in
/// confusing ways without one, which is why this happens even for
/// `--network none`.
///
/// Built as a fixed 40-byte message on the stack: the child cannot
/// allocate, and nothing here varies.
///
/// # Safety
///
/// Child-side safe: one `socket`, one `send`, one `recv`, no allocation.
pub fn bring_up_loopback() -> Result<(), Errno> {
    const RTM_NEWLINK: u16 = 16;
    const NLM_F_REQUEST: u16 = 0x1;
    const NLM_F_ACK: u16 = 0x4;
    const IFLA_IFNAME: u16 = 3;
    const IFF_UP: u32 = 0x1;

    let mut msg = [0u8; 40];
    // nlmsghdr
    msg[0..4].copy_from_slice(&40u32.to_ne_bytes());
    msg[4..6].copy_from_slice(&RTM_NEWLINK.to_ne_bytes());
    msg[6..8].copy_from_slice(&(NLM_F_REQUEST | NLM_F_ACK).to_ne_bytes());
    msg[8..12].copy_from_slice(&1u32.to_ne_bytes()); // seq
    // pid 0: the kernel fills it in
    // ifinfomsg: family AF_UNSPEC, type 0, index 0, flags IFF_UP, change IFF_UP
    msg[24..28].copy_from_slice(&IFF_UP.to_ne_bytes());
    msg[28..32].copy_from_slice(&IFF_UP.to_ne_bytes());
    // rtattr IFLA_IFNAME = "lo\0"
    //
    // By NAME rather than by index 1. A fresh namespace does put `lo` at
    // index 1, but naming it costs eight bytes and does not depend on that
    // staying true.
    msg[32..34].copy_from_slice(&7u16.to_ne_bytes());
    msg[34..36].copy_from_slice(&IFLA_IFNAME.to_ne_bytes());
    msg[36..39].copy_from_slice(b"lo\0");

    // Raw libc, not rustix: netlink is three calls and the packet is ours
    // either way, so the socket loop stays where the message format is.
    let sock = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_ROUTE,
        )
    };
    if sock < 0 {
        return Err(last_errno());
    }
    let sock = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(sock) };

    let sent = unsafe {
        libc::send(
            sock.as_raw_fd(),
            msg.as_ptr() as *const libc::c_void,
            msg.len(),
            0,
        )
    };
    if sent < 0 {
        return Err(last_errno());
    }

    // The ACK carries the kernel's errno for the request, which is the only
    // way to find out it was rejected: `send` succeeding says nothing.
    let mut reply = [0u8; 256];
    let n = unsafe {
        libc::recv(
            sock.as_raw_fd(),
            reply.as_mut_ptr() as *mut libc::c_void,
            reply.len(),
            0,
        )
    };
    if n < 0 {
        return Err(last_errno());
    }
    if n as usize >= 20 {
        let kind = u16::from_ne_bytes([reply[4], reply[5]]);
        // NLMSG_ERROR == 2; an error field of 0 is an acknowledgement.
        if kind == 2 {
            let err = i32::from_ne_bytes([reply[16], reply[17], reply[18], reply[19]]);
            if err != 0 {
                return Err(Errno::from_raw_os_error(-err));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hazard this parser exists for, tested deterministically: a
    /// process can be named so that splitting on the *first* `)` shifts
    /// every later field.
    #[test]
    fn num_threads_survives_a_hostile_comm() {
        // A normal line: num_threads is 4.
        let normal = "42 (bash) S 1 42 42 0 -1 4194304 500 0 0 0 1 2 3 4 20 0 4 0 900 0 0";
        assert_eq!(parse_num_threads(normal), Some(4));

        // Same line, but the executable is named `evil) 0 R 1`. Splitting on
        // the first `)` would read a field from the comm itself.
        let hostile = "42 (evil) 0 R 1) S 1 42 42 0 -1 4194304 500 0 0 0 1 2 3 4 20 0 7 0 900 0 0";
        assert_eq!(
            parse_num_threads(hostile),
            Some(7),
            "split on the first ')' instead of the last"
        );

        assert_eq!(parse_num_threads("nonsense"), None);
        assert_eq!(parse_num_threads("42 (bash) S 1"), None);
    }

    /// And the live reading has to agree with the kernel's own answer.
    ///
    /// Deliberately not written as "spawn a thread, assert the count rose by
    /// one": `cargo test` runs tests on a thread pool, so the ambient count
    /// moves under you and that assertion fails on a loaded machine. Compare
    /// against `/proc/self/task` instead, retrying until two reads agree -
    /// a parser reading the wrong field never agrees.
    #[test]
    fn thread_count_agrees_with_proc_self_task() {
        for _ in 0..50 {
            let n = thread_count().expect("read /proc/self/stat");
            let tasks = std::fs::read_dir("/proc/self/task")
                .expect("read /proc/self/task")
                .count() as u64;
            if n == tasks {
                assert!(n >= 1);
                return;
            }
        }
        panic!("thread_count never agreed with /proc/self/task");
    }

    /// The constants are load-bearing and silently wrong is the failure mode
    /// we are defending against, so assert the values rather than trusting
    /// that they were transcribed correctly.
    #[test]
    fn clone_constants_match_linux_sched_h() {
        assert_eq!(CLONE_NEWNS, 0x0002_0000);
        assert_eq!(CLONE_PIDFD, 0x0000_1000);
        assert_eq!(CLONE_NEWCGROUP, 0x0200_0000);
        assert_eq!(CLONE_NEWUTS, 0x0400_0000);
        assert_eq!(CLONE_NEWIPC, 0x0800_0000);
        assert_eq!(CLONE_NEWUSER, 0x1000_0000);
        assert_eq!(CLONE_NEWPID, 0x2000_0000);
        assert_eq!(CLONE_NEWNET, 0x4000_0000);
        // The two that do not fit in a `c_int`, which is the whole point.
        assert_eq!(CLONE_CLEAR_SIGHAND, 0x1_0000_0000);
        assert_eq!(CLONE_INTO_CGROUP, 0x2_0000_0000);
    }
}
