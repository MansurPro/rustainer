//! `cp`: files between a running container and the host.
//!
//! The container side is always done by a process that has joined the
//! container's mount namespace (`exec::enter_filesystem`), never by
//! reaching in through `/proc/<pid>/root`. From outside, a symlink in
//! the container that points at `/etc` points at the host's `/etc`, and
//! a copy "into the container" through it writes the host's files -
//! the bug Docker fixed twice (CVE-2018-15664, CVE-2019-14271). From
//! inside, there is no host to reach.
//!
//! So the container side speaks tar on a pipe: `cp id:path -` writes
//! one, `cp - id:dir` reads one. A copy to or from a host path is this
//! command running itself for the container side and doing the host
//! side here. Those two forms are also all the Docker API's `archive`
//! endpoints need.
//!
//! A container that is not running has no namespace to join. Reading
//! from one is done over its layers in user space, the way a build's
//! `COPY --from` reads an image: symlinks are followed by hand, inside
//! the layers, and never by the kernel.
//!
//! Writing into one is a write to its upper layer, done with the same
//! care an overlay takes: a file put where a deletion was recorded
//! replaces the record, and a directory put there is marked opaque, so
//! that what was deleted beneath it stays deleted.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, Result, bail};
use clap::Args;
use rustainer_core::state::Paths;

#[derive(Args)]
pub struct CpArgs {
    /// Print what is at the container path, as JSON, and copy nothing.
    #[arg(long, hide = true)]
    stat: bool,
    /// `container:path`, a host path, or `-` for a tar on standard input.
    src: String,
    /// `container:path`, a host path, or `-` for a tar on standard output.
    #[arg(required_unless_present = "stat")]
    dst: Option<String>,
}

/// `web:/etc/hosts` is a container's path; `./a:b` and `/a:b` are files.
fn in_container(s: &str) -> Option<(&str, &str)> {
    let (id, path) = s.split_once(':')?;
    (!id.is_empty() && !id.contains('/') && !id.starts_with('.')).then_some((id, path))
}

/// The last name in a path, or `.` for the root.
fn top_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(|| ".".into(), |n| n.to_string_lossy().into_owned())
}

/// Everything a container's filesystem is made of, bottom first: its
/// image's layers and then what it has written.
fn layers_of(paths: &Paths, id: &str) -> Result<Vec<PathBuf>> {
    let cfg = rustainer_core::supervise::Config::load(paths, id)
        .with_context(|| format!("no such container: {id}"))?;
    if cfg.layers.is_empty() {
        bail!("{id} runs on a directory, not on an image; its files are where you put them");
    }
    let mut layers: Vec<PathBuf> = cfg.layers.iter().map(PathBuf::from).collect();
    let upper = cfg
        .overlay_dir
        .as_ref()
        .map_or_else(|| paths.dir(id), PathBuf::from)
        .join("upper");
    if upper.is_dir() {
        layers.push(upper);
    }
    Ok(layers)
}

fn running(paths: &Paths, id: &str) -> bool {
    rustainer_core::state::State::load(paths, id)
        .is_ok_and(|s| s.observed_status() == rustainer_core::state::Status::Running)
}

/// A scratch directory in the store's tree, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(what: &str) -> Result<Self> {
        let dir = rustainer_image::Store::default_root()
            .join("build")
            .join(format!("{what}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `diff`: what a container has changed in its filesystem, read off
/// its writable layer. `A` added, `C` changed, `D` deleted, as Docker
/// prints them; a directory something changed under is itself `C`.
pub fn cmd_diff(paths: &Paths, id: &str) -> Result<ExitCode> {
    fn walk(
        upper: &Path,
        lower: &[PathBuf],
        rel: &Path,
        out: &mut Vec<(char, PathBuf)>,
    ) -> Result<()> {
        let mut entries: Vec<_> = std::fs::read_dir(upper.join(rel))?
            .filter_map(Result::ok)
            .collect();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for e in entries {
            let child = rel.join(e.file_name());
            let md = std::fs::symlink_metadata(e.path())?;
            if crate::build::is_whiteout_device(&md) {
                out.push(('D', child));
                continue;
            }
            let was = crate::build::exists_in(lower, &child);
            out.push((if was { 'C' } else { 'A' }, child.clone()));
            if md.is_dir() {
                walk(upper, lower, &child, out)?;
            }
        }
        Ok(())
    }
    let mut layers = layers_of(paths, id)?;
    let cfg = rustainer_core::supervise::Config::load(paths, id)?;
    if layers.len() == cfg.layers.len() {
        // No writable layer was ever made, so nothing was ever written.
        return Ok(ExitCode::SUCCESS);
    }
    let upper = layers.pop().unwrap_or_default();
    let mut out = Vec::new();
    walk(&upper, &layers, Path::new(""), &mut out)
        .with_context(|| format!("reading what {id} has written"))?;
    for (kind, path) in out {
        println!("{kind} /{}", path.display());
    }
    Ok(ExitCode::SUCCESS)
}

#[derive(Args)]
pub struct ExportArgs {
    /// Write to this file instead of standard output.
    #[arg(short, long)]
    output: Option<PathBuf>,
    container: String,
}

/// `export`: a container's whole filesystem as one tar - its image's
/// layers and what it wrote, merged, with nothing of what is mounted
/// over them. Running or not.
pub fn cmd_export(paths: &Paths, a: ExportArgs) -> Result<ExitCode> {
    use std::io::IsTerminal;
    let layers = layers_of(paths, &a.container)?;
    let out: Box<dyn std::io::Write> = match &a.output {
        Some(p) => Box::new(std::io::BufWriter::new(
            std::fs::File::create(p).with_context(|| format!("creating {}", p.display()))?,
        )),
        None if std::io::stdout().is_terminal() => {
            bail!("refusing to write an archive to a terminal; use -o FILE or redirect")
        }
        None => Box::new(std::io::stdout().lock()),
    };
    let scratch = Scratch::new("export")?;
    let tree = scratch.0.join("rootfs");
    crate::build::copy_merged(&layers, Path::new(""), &tree)
        .with_context(|| format!("reading the filesystem of {}", a.container))?;
    let mut b = tar::Builder::new(out);
    b.follow_symlinks(false);
    b.append_dir_all(".", &tree)?;
    b.finish()?;
    Ok(ExitCode::SUCCESS)
}

pub fn cmd_cp(paths: &Paths, root: Option<&Path>, a: CpArgs) -> Result<ExitCode> {
    let enter = |id: &str| {
        rustainer_core::exec::enter_filesystem(paths, id).with_context(|| format!("entering {id}"))
    };
    if a.stat {
        let (id, path) = in_container(&a.src).context("--stat takes container:path")?;
        let missing = || format!("no such file or directory in {id}: {path}");
        // Asked before entering: afterwards the state directory is
        // somewhere this process can no longer see.
        let live = running(paths, id);
        let p = if live {
            enter(id)?;
            Path::new("/").join(path)
        } else {
            // Its layers, read from outside; the name stays the one asked for.
            let layers = layers_of(paths, id)?;
            let rel = crate::build::follow(&layers, Path::new(path.trim_start_matches('/')));
            crate::build::visible(&layers, &rel)
                .into_iter()
                .next()
                .with_context(missing)?
        };
        let m = std::fs::symlink_metadata(&p).with_context(missing)?;
        let link = std::fs::read_link(&p)
            .map(|l| l.to_string_lossy().into_owned())
            .unwrap_or_default();
        let p = Path::new("/").join(path);
        println!(
            "{}",
            serde_json::json!({
                "name": top_name(&p), "size": m.size(), "mode": m.mode(),
                "mtime": m.mtime(), "linkTarget": link,
                // Following a symlink, which from in here leads only
                // to somewhere else in the container.
                "dir": m.is_dir() || (live && p.is_dir()),
            })
        );
        return Ok(ExitCode::SUCCESS);
    }
    let dst = a.dst.unwrap_or_default();
    match (in_container(&a.src), in_container(&dst)) {
        (Some(_), Some(_)) => {
            bail!("copying between two containers is not supported; copy through the host")
        }
        (None, None) => bail!("one side must be container:path"),
        (Some((id, path)), None) if dst == "-" && !running(paths, id) => {
            let layers = layers_of(paths, id)?;
            let rel = crate::build::follow(&layers, Path::new(path.trim_start_matches('/')));
            let top = top_name(&Path::new("/").join(path));
            let scratch = Scratch::new("cp")?;
            let copy = scratch.0.join("it");
            crate::build::copy_merged(&layers, &rel, &copy)
                .with_context(|| format!("no such file or directory in {id}: {path}"))?;
            pack(&copy, &top, std::io::stdout().lock())?;
        }
        (Some((id, path)), None) if dst == "-" => {
            enter(id)?;
            let p = Path::new("/").join(path);
            pack(&p, &top_name(&p), std::io::stdout().lock())
                .with_context(|| format!("reading {path} in {id}"))?;
        }
        (None, Some((id, path))) if a.src == "-" && !running(paths, id) => {
            into_stopped(paths, id, path)?;
        }
        (None, Some((id, path))) if a.src == "-" => {
            enter(id)?;
            let dir = Path::new("/").join(path);
            if !dir.is_dir() {
                bail!("{path} is not a directory in {id}");
            }
            let mut ar = tar::Archive::new(std::io::stdin().lock());
            ar.set_preserve_permissions(true);
            ar.unpack(&dir)
                .with_context(|| format!("writing to {path} in {id}"))?;
        }
        (Some((id, path)), None) => to_host(root, id, path, Path::new(&dst))?,
        (None, Some((id, path))) => from_host(root, Path::new(&a.src), id, path)?,
    }
    Ok(ExitCode::SUCCESS)
}

/// Unpack the tar on standard input into directory `path` of a
/// container that is not running, by writing its upper layer.
fn into_stopped(paths: &Paths, id: &str, path: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Component;
    let mut all = layers_of(paths, id)?;
    let cfg = rustainer_core::supervise::Config::load(paths, id)?;
    if all.len() == cfg.layers.len() {
        bail!("{id} has no writable layer to copy into");
    }
    // Held while its files are changed: a start in the middle would
    // mount a layer that is half written.
    let _lock = rustainer_core::state::Lock::acquire(&paths.lock_file(id))
        .context("locking the container")?;
    if running(paths, id) {
        bail!("{id} was started meanwhile; copy again");
    }
    let rel = crate::build::follow(&all, Path::new(path.trim_start_matches('/')));
    let plain = rel.components().all(|c| matches!(c, Component::Normal(_)));
    if !plain || !(rel.as_os_str().is_empty() || crate::build::is_dir_in(&all, &rel)) {
        bail!("{path} is not a directory in {id}");
    }
    let upper = all.pop().unwrap_or_default();
    // The directory itself, made real in the upper layer: the merged
    // view says it is a directory, so nothing in this layer denies it,
    // and a plain directory here merges with the ones below.
    let mut at = upper.clone();
    let mut seen = PathBuf::new();
    for c in rel.components() {
        at.push(c);
        seen.push(c);
        if !std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir()) {
            std::fs::create_dir(&at).with_context(|| format!("making {}", at.display()))?;
            if let Some(below) = crate::build::visible(&all, &seen).first()
                && let Ok(m) = std::fs::symlink_metadata(below)
            {
                let _ = std::fs::set_permissions(&at, std::fs::Permissions::from_mode(m.mode()));
                let _ = std::os::unix::fs::lchown(&at, Some(m.uid()), Some(m.gid()));
            }
        }
    }
    // Unpacked beside the upper layer, on its filesystem, so each file
    // then moves into place by a rename; `unpack` keeps the archive's
    // names inside the directory it is given.
    struct Gone(PathBuf);
    impl Drop for Gone {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let staging = Gone(upper.with_file_name(format!("cp-in-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&staging.0);
    std::fs::create_dir(&staging.0)?;
    let mut ar = tar::Archive::new(std::io::stdin().lock());
    ar.set_preserve_permissions(true);
    ar.unpack(&staging.0).context("unpacking what was sent")?;
    // Which spelling this user's overlay mounts read.
    let every_id = std::fs::read_to_string("/proc/self/uid_map")
        .is_ok_and(|m| m.split_whitespace().collect::<Vec<_>>() == ["0", "0", "4294967295"]);
    let opaque = if every_id {
        c"trusted.overlay.opaque"
    } else {
        c"user.overlay.opaque"
    };
    place(&staging.0, &at, &rel, opaque).with_context(|| format!("writing to {path} in {id}"))
}

/// Move everything under `from` into `to`, a directory of an overlay's
/// upper layer, as the overlay itself would have written it.
fn place(from: &Path, to: &Path, rel: &Path, opaque: &std::ffi::CStr) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let (src, dst, child) = (e.path(), to.join(e.file_name()), rel.join(e.file_name()));
        let coming = std::fs::symlink_metadata(&src)?;
        let there = std::fs::symlink_metadata(&dst).ok();
        if coming.is_dir() {
            if !there.as_ref().is_some_and(std::fs::Metadata::is_dir) {
                // Something of this layer stood here: a file, or the
                // record of a deletion. Either hid whatever directory
                // the layers below have at this name, and it must stay
                // hidden - or deleted files come back inside the new one.
                let hid = there.is_some();
                if hid {
                    std::fs::remove_file(&dst)?;
                }
                std::fs::create_dir(&dst)?;
                std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(coming.mode()))?;
                if hid {
                    rustix::fs::setxattr(&dst, opaque, b"y", rustix::fs::XattrFlags::empty())
                        .with_context(|| format!("marking /{} opaque", child.display()))?;
                }
            }
            place(&src, &dst, &child, opaque)?;
        } else {
            match &there {
                Some(m) if m.is_dir() => {
                    bail!("/{} is a directory in the container", child.display())
                }
                Some(_) => std::fs::remove_file(&dst)?,
                None => {}
            }
            std::fs::rename(&src, &dst)?;
        }
    }
    Ok(())
}

/// A tar of `path`, under the name `name`. Symlinks go in as symlinks.
fn pack(path: &Path, name: &str, out: impl std::io::Write) -> Result<()> {
    let mut b = tar::Builder::new(out);
    b.follow_symlinks(false);
    if std::fs::symlink_metadata(path)?.is_dir() {
        b.append_dir_all(name, path)?;
    } else {
        b.append_path_with_name(path, name)?;
    }
    b.finish()?;
    Ok(())
}

/// This command again, for the side that happens inside the container.
fn me(root: Option<&Path>) -> Result<Command> {
    // Not `current_exe`: this may be running from a sealed copy of
    // itself in memory, which has no path to start again from.
    let mut c = Command::new("/proc/self/exe");
    if let Some(r) = root {
        c.arg("--root").arg(r);
    }
    c.arg("cp");
    Ok(c)
}

fn to_host(root: Option<&Path>, id: &str, path: &str, dst: &Path) -> Result<()> {
    let top = top_name(Path::new(path));
    // Into a directory that exists, under its own name; otherwise as
    // the name given. `cp`'s rule, and Docker's.
    let (base, last) = if dst.is_dir() {
        (dst.to_path_buf(), dst.join(&top))
    } else {
        let parent = dst.parent().filter(|p| !p.as_os_str().is_empty());
        (
            parent.unwrap_or(Path::new(".")).to_path_buf(),
            dst.to_path_buf(),
        )
    };
    if top == "." || std::fs::symlink_metadata(&last).is_ok_and(|m| m.is_dir()) {
        bail!(
            "{} is in the way; copy to a name that does not exist yet",
            last.display()
        );
    }
    // Unpacked beside where it is going and then renamed, so the
    // archive's own names never meet the names already there.
    let tmp = base.join(format!(".rustainer-cp-{}", std::process::id()));
    std::fs::create_dir(&tmp).with_context(|| format!("writing in {}", base.display()))?;
    let done = (|| {
        let mut child = me(root)?
            .args([&format!("{id}:{path}"), "-"])
            .stdout(Stdio::piped())
            .spawn()?;
        let unpacked = tar::Archive::new(child.stdout.take().context("no pipe")?).unpack(&tmp);
        if !child.wait()?.success() {
            bail!("could not read {path} in {id}");
        }
        unpacked?;
        std::fs::rename(tmp.join(&top), &last)
            .with_context(|| format!("putting it at {}", last.display()))
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    done
}

fn from_host(root: Option<&Path>, src: &Path, id: &str, path: &str) -> Result<()> {
    let src: PathBuf = src
        .canonicalize()
        .with_context(|| format!("no such file or directory: {}", src.display()))?;
    let stat = me(root)?
        .args(["--stat", &format!("{id}:{path}")])
        .stderr(Stdio::null())
        .output()?;
    let is_dir = serde_json::from_slice::<serde_json::Value>(&stat.stdout)
        .ok()
        .is_some_and(|v| v["dir"] == true);
    let target = Path::new("/").join(path);
    let (dir, top) = if is_dir {
        (target.clone(), top_name(&src))
    } else {
        (
            target.parent().unwrap_or(Path::new("/")).to_path_buf(),
            top_name(&target),
        )
    };
    let mut child = me(root)?
        .args(["-", &format!("{id}:{}", dir.display())])
        .stdin(Stdio::piped())
        .spawn()?;
    let packed = pack(&src, &top, child.stdin.take().context("no pipe")?);
    if !child.wait()?.success() {
        bail!("could not write to {path} in {id}");
    }
    packed.with_context(|| format!("reading {}", src.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_container_path_is_told_from_a_file_with_a_colon_in_it() {
        assert_eq!(in_container("web:/etc/hosts"), Some(("web", "/etc/hosts")));
        assert_eq!(in_container("web:"), Some(("web", "")));
        assert_eq!(in_container("./a:b"), None);
        assert_eq!(in_container("/tmp/a:b"), None);
        assert_eq!(in_container("plain"), None);
        assert_eq!(in_container("-"), None);
        assert_eq!(top_name(Path::new("/")), ".");
        assert_eq!(top_name(Path::new("/etc/hosts")), "hosts");
    }
}
