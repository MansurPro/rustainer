//! Image pulling, verification and extraction.
//!
//! A separate subsystem from container execution, with one narrow
//! interface: this produces a content-addressed store and a materialised
//! rootfs; the runtime consumes a directory path and a config. Neither
//! calls into the other (RND.md §18.4).
//!
//! Synchronous throughout. Nothing here may introduce an executor, because
//! this code runs in the same process that later calls `clone3`.

use crate::{extract, registry};

use std::io::Write;
use std::path::{Path, PathBuf};

pub use crate::reference::Reference;
use crate::registry::{Client, Fetched, ImageConfig, sha256_hex};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Registry(#[from] registry::Error),
    #[error(transparent)]
    Extract(#[from] extract::Error),
    #[error("{0}")]
    Reference(String),
    #[error(
        "layer {index} does not match the image config: the uncompressed bytes hash to \
         {actual}, but the config declares diff_id {expected}. The compressed blob matched \
         its own digest, so this is a layer that is internally consistent and does not \
         belong to this image."
    )]
    DiffIdMismatch {
        index: usize,
        expected: String,
        actual: String,
    },
    #[error(
        "no image {reference:?} in the local store. `rustainer images` lists what is \
         there, by the same name it accepts here."
    )]
    NoSuchImage { reference: String },
    #[error(
        "{reference:?} has no stored manifest, so there is nothing to push. It was \
         pulled by a version that did not keep one; pull it again."
    )]
    NoManifest { reference: String },
    #[error(
        "the blob {digest} is not in the local store, so this image cannot be \
         pushed whole. Pull it again to repopulate the store."
    )]
    MissingBlob { digest: String },
    #[error("{op} {path}: {source}")]
    Io {
        op: &'static str,
        path: String,
        #[source]
        source: std::io::Error,
    },
}

fn io(op: &'static str, path: impl AsRef<Path>) -> impl FnOnce(std::io::Error) -> Error {
    let path = path.as_ref().display().to_string();
    move |source| Error::Io { op, path, source }
}

/// Where images live.
///
/// ```text
/// <root>/blobs/sha256/<hex>             verified bytes, by digest
/// <root>/images/<manifest-digest>/      rootfs/ and config.json
/// <root>/tags/<key>                     reference -> manifest digest
/// ```
///
/// Flat extraction per image, not shared layers: stage 7 introduces
/// OverlayFS and keys extracted layers by ChainID. Keeping the store
/// content-addressed from the start is what makes that an addition rather
/// than a migration.
#[derive(Clone, Debug)]
pub struct Store {
    root: PathBuf,
    /// The architecture to pull instead of this machine's.
    arch: Option<String>,
}

/// What the runtime needs to run an image.
#[derive(Clone, Debug)]
pub struct Materialised {
    /// Extracted layer directories, lowest first.
    ///
    /// Kept separate rather than flattened into one tree: that is what
    /// lets two containers from one image share the read-only layers and
    /// each get a private writable upper, and what makes a second image
    /// sharing a base layer cost nothing.
    pub layers: Vec<PathBuf>,
    /// The identity of each of those layers, in the same order.
    ///
    /// Carried rather than re-derived from the directory names: the
    /// store strips the `sha256:` prefix when naming a directory, and a
    /// caller that reads it back gets a string that looks like a diff_id
    /// and is not one. A build that put those in an image config
    /// produced a config no puller would accept.
    pub diff_ids: Vec<String>,
    pub digest: String,
    pub env: Vec<String>,
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub working_dir: Option<String>,
    pub user: Option<String>,
    /// The image's own healthcheck, if it has one.
    pub healthcheck: Option<Health>,
    /// `STOPSIGNAL`, as the image wrote it: `SIGQUIT`, `QUIT` or `3`.
    pub stop_signal: Option<String>,
    /// `ONBUILD` instructions: what a build FROM this image runs first.
    pub on_build: Vec<String>,
    /// `VOLUME` paths: where the image expects data that is not part of
    /// the container's own layer.
    pub volumes: Vec<String>,
    pub report: extract::Report,
}

/// A healthcheck ready to run: the command as an argv, times in seconds.
#[derive(Clone, Debug, PartialEq)]
pub struct Health {
    pub test: Vec<String>,
    pub interval: u64,
    pub retries: u64,
}

impl Health {
    fn from_config(h: registry::HealthConfig) -> Option<Self> {
        let test = h.test.unwrap_or_default();
        let test = match test.split_first() {
            Some((kind, rest)) if kind == "CMD" && !rest.is_empty() => rest.to_vec(),
            Some((kind, [cmd])) if kind == "CMD-SHELL" => {
                vec!["/bin/sh".into(), "-c".into(), cmd.clone()]
            }
            // NONE, or nothing: the image says not to check.
            _ => return None,
        };
        Some(Self {
            test,
            // Zero is how a config says "the default", which is Docker's.
            interval: h
                .interval
                .filter(|n| *n > 0)
                .map_or(30, |n| n.div_ceil(1_000_000_000)),
            retries: h.retries.filter(|n| *n > 0).unwrap_or(3),
        })
    }
}

impl Materialised {
    /// `entrypoint + cmd`, the way the spec composes them.
    pub fn command(&self) -> Vec<String> {
        let mut v = self.entrypoint.clone();
        v.extend(self.cmd.iter().cloned());
        v
    }
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            arch: None,
        }
    }

    /// Pull for another platform: Docker's `--platform`, as `linux/amd64`
    /// or just `amd64`. Running the result needs the kernel to have an
    /// emulator registered (binfmt_misc), exactly as it does for Docker.
    pub fn platform(mut self, platform: Option<&str>) -> Self {
        // ponytail: the OS part is ignored - only Linux runs here - and so
        // is the variant, which no index this was tried on needed.
        self.arch = platform.map(|p| p.split('/').nth(1).unwrap_or(p).to_owned());
        self
    }

    pub fn default_root() -> PathBuf {
        if let Some(v) = std::env::var_os("RUSTAINER_IMAGE_ROOT") {
            return PathBuf::from(v);
        }
        if rustix::process::geteuid().is_root() {
            return PathBuf::from("/var/lib/rustainer");
        }
        match std::env::var_os("HOME") {
            Some(h) => PathBuf::from(h).join(".local/share/rustainer"),
            None => PathBuf::from("/tmp/rustainer-images"),
        }
    }

    fn blob_path(&self, digest: &str) -> PathBuf {
        self.root
            .join("blobs/sha256")
            .join(digest.trim_start_matches("sha256:"))
    }
    fn image_dir(&self, digest: &str) -> PathBuf {
        self.root
            .join("images")
            .join(digest.trim_start_matches("sha256:"))
    }
    /// Extracted layers, keyed by their uncompressed digest.
    ///
    /// Partitioned by extended-attribute mode, because a layer written
    /// with `trusted.overlay.*` whiteouts is silently unreadable by a
    /// `userxattr` mount and vice versa: deleted files quietly reappear.
    /// Sharing one directory between the two modes corrupts both.
    fn layer_dir(&self, diff_id: &str, userxattr: bool) -> PathBuf {
        self.root
            .join(if userxattr { "layers-user" } else { "layers" })
            .join(diff_id.trim_start_matches("sha256:"))
    }

    /// Where a layer with this `diff_id` lives, or would live, for the
    /// kind of mount this process can make.
    /// The compressed blob a layer was already written as, `(digest,
    /// size)`, if that was noted and the blob is still there at that
    /// size. A build asks so that it need not read a layer it reuses.
    pub fn known_blob(&self, diff_id: &str) -> Option<(String, u64)> {
        let note = self
            .root
            .join("blobs/by-layer")
            .join(diff_id.trim_start_matches("sha256:"));
        let n = std::fs::read_to_string(note).ok()?;
        let (d, size) = n.trim().split_once(' ')?;
        let size: u64 = size.parse().ok()?;
        let blob = self
            .root
            .join("blobs/sha256")
            .join(d.trim_start_matches("sha256:"));
        (std::fs::metadata(blob).ok()?.len() == size).then(|| (d.to_owned(), size))
    }

    pub fn layer_path(&self, diff_id: &str) -> PathBuf {
        self.layer_dir(diff_id, Self::userxattr())
    }

    /// Put a built layer in the store now, rather than when its image
    /// is tagged, and return where it is. A layer already there is the
    /// same content by definition and the new copy is dropped.
    ///
    /// This is what makes a build's steps reusable by the NEXT build
    /// even when this one fails further on: the work done so far is
    /// kept under the name its content gives it.
    pub fn commit_layer(&self, diff_id: &str, dir: &Path) -> Result<PathBuf, Error> {
        let dest = self.layer_path(diff_id);
        if dir == dest {
            return Ok(dest);
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(io("creating the layer store", parent))?;
        }
        if dest.exists() {
            let _ = std::fs::remove_dir_all(dir);
        } else {
            std::fs::rename(dir, &dest).map_err(io("committing a built layer", &dest))?;
        }
        Ok(dest)
    }

    /// Are we outside the initial user namespace?
    fn userxattr() -> bool {
        std::fs::read_to_string("/proc/self/uid_map")
            .map(|m| m.split_whitespace().collect::<Vec<_>>() != ["0", "0", "4294967295"])
            .unwrap_or(false)
    }
    /// This machine's architecture, as an image config spells it.
    fn host_arch() -> String {
        registry::normalise_arch(std::env::consts::ARCH)
    }

    /// The architecture this store is being asked about: the one named
    /// with `platform`, or this machine's.
    fn wanted(&self) -> String {
        self.arch
            .as_deref()
            .map_or_else(Self::host_arch, registry::normalise_arch)
    }

    /// The `tags` or `names` directory of one architecture.
    ///
    /// A tag names one image a platform. `alpine:3.21` for this machine
    /// and `alpine:3.21` for another are two images, and before they
    /// were kept apart the second pull replaced the first: asking for
    /// an amd64 build on an arm64 machine left `alpine:3.21` pointing
    /// at something this machine cannot run. This machine's are where
    /// they always were, so a store from before needs nothing done to
    /// it; every other architecture's are beside them, as `tags-amd64`.
    fn index(&self, what: &str, arch: &str) -> PathBuf {
        if arch == Self::host_arch() {
            return self.root.join(what);
        }
        let safe: String = arch
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        self.root.join(format!("{what}-{safe}"))
    }

    fn tag_path(&self, key: &str) -> PathBuf {
        self.index("tags", &self.wanted()).join(key)
    }

    /// The architecture an image is to be filed under: what its config
    /// says it is, whatever was asked for - so that an archive of
    /// another machine's image, loaded here, is not mistaken for ours.
    fn arch_of(&self, config_bytes: &[u8]) -> String {
        serde_json::from_slice::<ImageConfig>(config_bytes)
            .ok()
            .and_then(|c| c.architecture)
            .filter(|a| !a.is_empty())
            .map_or_else(|| self.wanted(), |a| registry::normalise_arch(&a))
    }

    /// Point a reference at a manifest, and remember how it was spelled.
    ///
    /// The key is lossy on purpose - `/`, `:` and `@` all become `_` so
    /// it can be a file name - which means it cannot be turned back into
    /// a reference: `a_b` may have been `a/b` or `a_b`. So the spelling
    /// is kept beside it. Best effort: an image whose name could not be
    /// recorded is still a perfectly good image, listed by its key.
    fn record_tag(&self, r: &Reference, digest: &str, arch: &str) -> Result<(), Error> {
        let tags = self.index("tags", arch);
        std::fs::create_dir_all(&tags).map_err(io("creating", &tags))?;
        let tag = tags.join(r.store_key());
        std::fs::write(&tag, digest).map_err(io("recording the tag", &tag))?;
        let names = self.index("names", arch);
        let _ = std::fs::create_dir_all(&names);
        let _ = std::fs::write(names.join(r.store_key()), r.to_string());
        Ok(())
    }

    /// The reference a listed key was stored under, where that is known.
    /// Unknown for anything stored before names were kept.
    pub fn name_of(&self, key: &str) -> Option<String> {
        let s = std::fs::read_to_string(self.index("names", &self.wanted()).join(key)).ok()?;
        Some(s.trim().to_owned()).filter(|s| !s.is_empty())
    }

    pub fn prepare(&self) -> Result<(), Error> {
        for d in ["blobs/sha256", "images", "tags", "layers", "layers-user"] {
            let p = self.root.join(d);
            std::fs::create_dir_all(&p).map_err(io("creating", &p))?;
        }
        Ok(())
    }

    /// Images in the store, newest directory first is not tracked; sorted.
    pub fn list(&self) -> Result<Vec<(String, String)>, Error> {
        let dir = self.index("tags", &self.wanted());
        let mut out = Vec::new();
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return Ok(out);
        };
        for e in rd.flatten() {
            if let Ok(d) = std::fs::read_to_string(e.path()) {
                out.push((
                    e.file_name().to_string_lossy().into_owned(),
                    d.trim().to_owned(),
                ));
            }
        }
        out.sort();
        Ok(out)
    }

    /// The config and manifest behind a key that [`Store::list`] returned.
    ///
    /// Takes the key rather than a reference, because a reference has to
    /// be parsed and a key is already the file name: asking by key cannot
    /// disagree with the listing about which image is meant.
    pub fn inspect(&self, key: &str) -> Option<(ImageConfig, Option<registry::Manifest>)> {
        let digest = std::fs::read_to_string(self.tag_path(key)).ok()?;
        let dir = self.image_dir(digest.trim());
        let config = serde_json::from_slice(&std::fs::read(dir.join("config.json")).ok()?).ok()?;
        let manifest = std::fs::read(dir.join("manifest.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        Some((config, manifest))
    }

    /// When a name was last given to an image here, in seconds since
    /// 1970: the nearest thing to a date for an image whose config
    /// records none, as one built reproducibly does not.
    pub fn tagged_at(&self, reference: &str) -> Option<u64> {
        let by_reference = Reference::parse(reference)
            .ok()
            .map(|r| self.tag_path(&r.store_key()))
            .filter(|p| p.exists());
        let tag = by_reference.unwrap_or_else(|| self.tag_path(reference));
        let at = std::fs::metadata(tag).ok()?.modified().ok()?;
        Some(at.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs())
    }

    pub fn remove(&self, reference: &str) -> Result<(), Error> {
        // A reference, or the key `list` printed for it.
        //
        // Those are not the same string: a store key has `/` and `:`
        // replaced by `_`, so `mirror.gcr.io/library/alpine:3.21` is
        // listed as `mirror.gcr.io_library_alpine_3.21` - and feeding
        // that back produced "no such file" naming a path nobody typed.
        // A tool has to accept what it prints; the UI's remove button is
        // simply the first caller that had nothing else to pass.
        let by_reference = Reference::parse(reference)
            .ok()
            .map(|r| self.tag_path(&r.store_key()))
            .filter(|p| p.exists());
        let tag = match by_reference {
            Some(p) => p,
            None => {
                let direct = self.tag_path(reference);
                if direct.exists() {
                    direct
                } else {
                    // Report the reference form, which is what a person
                    // most likely meant, rather than whichever of the two
                    // we happened to try second.
                    self.tag_path(
                        &Reference::parse(reference)
                            .map_err(Error::Reference)?
                            .store_key(),
                    )
                }
            }
        };
        if !tag.exists() {
            // Said as the thing the person did, not as the path we
            // happened to build out of it.
            return Err(Error::NoSuchImage {
                reference: reference.to_owned(),
            });
        }
        let digest = std::fs::read_to_string(&tag).ok();
        std::fs::remove_file(&tag).map_err(io("removing the tag", &tag))?;
        if let Some(key) = tag.file_name() {
            let _ = std::fs::remove_file(self.index("names", &self.wanted()).join(key));
        }
        // Two references to one manifest - the same image pulled from a
        // mirror and from its origin, or simply tagged twice - share one
        // record. Removing the first used to delete it from under the
        // second, which then listed as present and failed to run.
        let shared = |d: &str| {
            self.list()
                .unwrap_or_default()
                .iter()
                .any(|(_, other)| other == d.trim())
        };
        if let Some(d) = digest.filter(|d| !shared(d)) {
            let dir = self.image_dir(d.trim());
            // Only this image's record goes. Blobs and extracted layers
            // stay: they are content-addressed, another image may share
            // them, and re-fetching is far more expensive than the disk.
            let _ = std::fs::remove_dir_all(&dir);
        }
        Ok(())
    }

    /// Everything the runtime needs, from the store alone, with no network.
    ///
    /// `run <image>` used to call [`Self::pull`] unconditionally, and
    /// `pull` begins by fetching the manifest - so starting a container
    /// from an image already on disk cost four TLS round-trips to the
    /// registry before anything was cloned. That was 870 of the 890
    /// milliseconds a container start took, and, worse than slow, it made
    /// a cached image **unrunnable offline**: the whole command failed at
    /// a DNS lookup for an image whose every byte was local.
    ///
    /// Returns `None` - never an error - when anything is missing or
    /// unreadable, so the caller simply falls back to pulling. A store
    /// that has been partly garbage-collected, or written by a build with
    /// a different `userxattr` setting, is not a failure; it is a cache
    /// miss.
    ///
    /// This is Docker's `--pull=missing`, which is Docker's default.
    pub fn local(&self, reference: &str) -> Option<Materialised> {
        let r = Reference::parse(reference).ok()?;
        let manifest_digest = std::fs::read_to_string(self.tag_path(&r.store_key())).ok()?;
        let manifest_digest = manifest_digest.trim();
        let config_bytes =
            std::fs::read(self.image_dir(manifest_digest).join("config.json")).ok()?;
        let config: ImageConfig = serde_json::from_slice(&config_bytes).ok()?;
        // Filed here before tags were kept an architecture apart: a
        // build for another machine under this one's name. Not a hit,
        // so the next pull puts the right one in its place.
        if config
            .architecture
            .as_deref()
            .is_some_and(|a| !a.is_empty() && registry::normalise_arch(a) != self.wanted())
        {
            return None;
        }

        // Every layer, in order, and all of them. A missing one means the
        // extracted tree is incomplete, and half an image is not a cache
        // hit - overlaying what is left would produce a filesystem that
        // looks plausible and is wrong.
        let userxattr = Self::userxattr();
        let mut layers = Vec::new();
        for diff_id in &config.rootfs.diff_ids {
            let dir = self.layer_dir(diff_id, userxattr);
            if !dir.is_dir() {
                return None;
            }
            layers.push(dir);
        }
        if layers.is_empty() {
            return None;
        }

        // An empty report, because this call extracted nothing. The
        // degradations a report carries are about an extraction that has
        // already happened and was already reported when it did.
        self.materialise(manifest_digest, &config, layers, extract::Report::default())
            .ok()
    }

    /// Take ownership of layers built locally, and tag them as an image.
    ///
    /// The counterpart of `pull` for an image nobody fetched. Each layer
    /// directory is MOVED into the store under its `diff_id`, which is
    /// what makes a build's layers shareable with a pulled image's: both
    /// are keyed by the hash of their uncompressed tar, so a `FROM
    /// alpine` build adds only the layers it actually created.
    ///
    /// A rename, not a copy: the directories are already on the same
    /// filesystem (the caller made them in the store's own tree), the
    /// trees are large, and a copy would double the disk for no gain.
    /// If one is already there, it is the same content by definition and
    /// the new copy is simply dropped.
    ///
    /// The blobs are written too, so the image can later be pushed
    /// without rebuilding it.
    pub fn adopt(
        &self,
        base: &[registry::Descriptor],
        layers: &[(String, PathBuf, Vec<u8>)],
        config_bytes: &[u8],
        reference: &str,
    ) -> Result<String, Error> {
        self.prepare()?;
        let userxattr = Self::userxattr();
        // The base image's layers come first and are already in the
        // store; the manifest has to name them anyway, or a push
        // uploads an image missing everything it was built on - and the
        // puller gets a diff_id mismatch on layer 0, which is a long way
        // from the cause.
        let mut layer_descriptors: Vec<registry::Descriptor> = base.to_vec();
        for (diff_id, dir, tar_bytes) in layers {
            let dest = self.layer_dir(diff_id, userxattr);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).map_err(io("creating the layer store", parent))?;
            }
            if dir == &dest {
                // Committed while it was being built, so there is
                // nothing to move - and removing "the duplicate" here
                // would be removing the layer.
            } else if dest.exists() {
                // Identical content under an identical name. Dropping the
                // duplicate is the whole benefit of content addressing.
                let _ = std::fs::remove_dir_all(dir);
            } else {
                std::fs::rename(dir, &dest).map_err(io("committing a built layer", &dest))?;
            }
            // Gzipped, because that is what a registry accepts and the
            // digest in the manifest is of the compressed bytes.
            //
            // Once per layer, not once per build: compressing is the
            // slowest thing a rebuild that changed nothing would do, so
            // what it came to is written down beside the blobs, keyed by
            // the layer's own identity. The note is only believed while
            // the blob it names is still there at the size it says.
            let note = self
                .root
                .join("blobs/by-layer")
                .join(diff_id.trim_start_matches("sha256:"));
            let (d, size) = match self.known_blob(diff_id) {
                Some(k) => k,
                None => {
                    let gz = {
                        use std::io::Write;
                        // The fastest level. This runs in every build
                        // and the blob is only read by a push, so the
                        // trade is the build's seconds against a tenth
                        // more to upload, once, later.
                        let mut e =
                            flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                        e.write_all(tar_bytes)
                            .map_err(io("compressing a layer", &dest))?;
                        e.finish().map_err(io("compressing a layer", &dest))?
                    };
                    // `sha256_hex` already returns a prefixed digest, and
                    // the blob store is keyed by the hex alone.
                    let d = registry::sha256_hex(&gz);
                    let blob = self
                        .root
                        .join("blobs/sha256")
                        .join(d.trim_start_matches("sha256:"));
                    if !blob.exists() {
                        std::fs::write(&blob, &gz).map_err(io("writing a layer blob", &blob))?;
                    }
                    if let Some(parent) = note.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::write(&note, format!("{d} {}", gz.len()));
                    (d, gz.len() as u64)
                }
            };
            layer_descriptors.push(registry::Descriptor {
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into(),
                digest: d,
                size,
                platform: None,
            });
        }

        let digest = registry::sha256_hex(config_bytes);
        let dir = self.image_dir(&digest);
        std::fs::create_dir_all(&dir).map_err(io("creating the image directory", &dir))?;
        let config_path = dir.join("config.json");
        std::fs::write(&config_path, config_bytes)
            .map_err(io("writing the config", &config_path))?;

        // The config is a blob too, and a push needs it by digest.
        let config_blob = self
            .root
            .join("blobs/sha256")
            .join(digest.trim_start_matches("sha256:"));
        std::fs::write(&config_blob, config_bytes)
            .map_err(io("writing the config blob", &config_blob))?;

        // A manifest describing what was just built, so `push` has the
        // same thing to work from whether the image was pulled or made.
        let manifest = registry::Manifest {
            schema_version: 2,
            media_type: "application/vnd.oci.image.manifest.v1+json".into(),
            config: registry::Descriptor {
                media_type: "application/vnd.oci.image.config.v1+json".into(),
                digest: digest.clone(),
                size: config_bytes.len() as u64,
                platform: None,
            },
            layers: layer_descriptors,
        };
        let manifest_path = dir.join("manifest.json");
        let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|source| {
            Error::Registry(registry::Error::Parse {
                what: "the manifest we just built".into(),
                source,
            })
        })?;
        std::fs::write(&manifest_path, &manifest_bytes)
            .map_err(io("writing the manifest", &manifest_path))?;

        let r = Reference::parse(reference).map_err(Error::Reference)?;
        self.record_tag(&r, &digest, &self.arch_of(config_bytes))?;
        Ok(digest)
    }

    /// The stored manifest for a local image, if there is one.
    /// The labels of a local image's config. Empty for an image that
    /// is not here or has none.
    pub fn labels(&self, reference: &str) -> std::collections::BTreeMap<String, String> {
        let read = || -> Option<std::collections::BTreeMap<String, String>> {
            let r = Reference::parse(reference).ok()?;
            let digest = std::fs::read_to_string(self.tag_path(&r.store_key())).ok()?;
            let bytes = std::fs::read(self.image_dir(digest.trim()).join("config.json")).ok()?;
            let config: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
            serde_json::from_value(config["config"]["Labels"].clone()).ok()
        };
        read().unwrap_or_default()
    }

    pub fn manifest_for(&self, reference: &str) -> Option<registry::Manifest> {
        let r = Reference::parse(reference).ok()?;
        let digest = std::fs::read_to_string(self.tag_path(&r.store_key())).ok()?;
        let bytes = std::fs::read(self.image_dir(digest.trim()).join("manifest.json")).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Upload a local image to a registry.
    ///
    /// Strictly additive, as RND.md §19 predicted: it shares the
    /// reference parsing, the transport and the token exchange that pull
    /// already needed, and adds three requests.
    ///
    /// Order is the only thing here that is not obvious, and it is not
    /// negotiable: **blobs first, manifest last**. A manifest naming
    /// blobs the registry does not have is a tag that resolves to a
    /// broken image, and not every registry checks.
    ///
    /// `source` is the image as it is known locally; `target` is where it
    /// is going. They differ whenever you push under a new name, which is
    /// most of the time.
    pub fn push(
        &self,
        source: &str,
        target: &str,
        credentials: Option<String>,
        mut progress: impl FnMut(&str),
    ) -> Result<String, Error> {
        let to = Reference::parse(target).map_err(Error::Reference)?;
        let mut client = Client::new().with_credentials(credentials).for_push();
        Ok(self
            .upload(source, &to, &mut client, false, &mut progress)?
            .0)
    }

    /// Give an image a second name. The image is not copied: a name is
    /// a pointer, and now there are two.
    pub fn tag(&self, source: &str, target: &str) -> Result<String, Error> {
        let from = Reference::parse(source).map_err(Error::Reference)?;
        let to = Reference::parse(target).map_err(Error::Reference)?;
        let none = || Error::NoSuchImage {
            reference: source.to_owned(),
        };
        let digest =
            std::fs::read_to_string(self.tag_path(&from.store_key())).map_err(|_| none())?;
        let digest = digest.trim().to_owned();
        let config =
            std::fs::read(self.image_dir(&digest).join("config.json")).map_err(|_| none())?;
        self.record_tag(&to, &digest, &self.arch_of(&config))?;
        Ok(digest)
    }

    /// An image's config, as it was stored: the document its history,
    /// labels and everything else are read from.
    pub fn config_json(&self, reference: &str) -> Option<Vec<u8>> {
        let r = Reference::parse(reference).ok()?;
        let digest = std::fs::read_to_string(self.tag_path(&r.store_key())).ok()?;
        std::fs::read(self.image_dir(digest.trim()).join("config.json")).ok()
    }

    /// The architectures a name has an image for in this store.
    pub fn platforms_of(&self, reference: &str) -> Vec<String> {
        let Ok(r) = Reference::parse(reference) else {
            return Vec::new();
        };
        let key = r.store_key();
        let mut out = Vec::new();
        for e in std::fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
        {
            let name = e.file_name().to_string_lossy().into_owned();
            let arch = match name.strip_prefix("tags") {
                Some("") => Self::host_arch(),
                Some(rest) => match rest.strip_prefix('-') {
                    Some(a) => a.to_owned(),
                    None => continue,
                },
                None => continue,
            };
            if e.path().join(&key).is_file() {
                out.push(arch);
            }
        }
        out.sort();
        out
    }

    /// Upload a name's image for each of several architectures, and
    /// then one index under the tag that says which is which: a
    /// multi-platform image. Each member goes in by its digest, so the
    /// tag names the index and nothing else.
    pub fn push_platforms(
        &self,
        source: &str,
        target: &str,
        credentials: Option<String>,
        arches: &[String],
        mut progress: impl FnMut(&str),
    ) -> Result<String, Error> {
        let to = Reference::parse(target).map_err(Error::Reference)?;
        let mut client = Client::new().with_credentials(credentials).for_push();
        let mut members = Vec::new();
        for arch in arches {
            progress(&format!("linux/{arch}"));
            let one = self.clone().platform(Some(arch));
            let (digest, size, media) =
                one.upload(source, &to, &mut client, true, &mut progress)?;
            members.push(serde_json::json!({
                "mediaType": media, "digest": digest, "size": size,
                "platform": { "architecture": arch, "os": "linux" },
            }));
        }
        let index = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": members,
        });
        progress("uploading the index");
        Ok(client.push_manifest(
            &to,
            "application/vnd.oci.image.index.v1+json",
            index.to_string().as_bytes(),
        )?)
    }

    /// Upload one image's blobs and its manifest - under the target's
    /// tag, or under the manifest's own digest. `(digest, size, media
    /// type)` of the manifest.
    fn upload(
        &self,
        source: &str,
        to: &Reference,
        client: &mut Client,
        by_digest: bool,
        progress: &mut dyn FnMut(&str),
    ) -> Result<(String, u64, String), Error> {
        let local = Reference::parse(source).map_err(Error::Reference)?;
        let tag = self.tag_path(&local.store_key());
        let image_digest = std::fs::read_to_string(&tag)
            .map_err(|_| Error::NoSuchImage {
                reference: source.to_owned(),
            })?
            .trim()
            .to_owned();
        let dir = self.image_dir(&image_digest);

        let manifest_path = dir.join("manifest.json");
        let manifest_bytes = std::fs::read(&manifest_path).map_err(|_| Error::NoManifest {
            reference: source.to_owned(),
        })?;
        let manifest: registry::Manifest =
            serde_json::from_slice(&manifest_bytes).map_err(|source| registry::Error::Parse {
                what: "the stored manifest".into(),
                source,
            })?;

        for d in manifest
            .layers
            .iter()
            .chain(std::iter::once(&manifest.config))
        {
            let blob = self
                .root
                .join("blobs/sha256")
                .join(d.digest.trim_start_matches("sha256:"));
            let bytes = std::fs::read(&blob).map_err(|_| Error::MissingBlob {
                digest: d.digest.clone(),
            })?;
            let short = &d.digest[..19.min(d.digest.len())];
            if client.push_blob(to, &d.digest, &bytes)? {
                progress(&format!("uploaded {short} ({} bytes)", bytes.len()));
            } else {
                progress(&format!("{short} is already there"));
            }
        }

        let media = if manifest.media_type.is_empty() {
            "application/vnd.oci.image.manifest.v1+json"
        } else {
            &manifest.media_type
        };
        progress("uploading the manifest");
        let name = match by_digest {
            true => sha256_hex(&manifest_bytes),
            false => to.tag.clone(),
        };
        let digest = client.push_manifest_as(to, &name, media, &manifest_bytes)?;
        Ok((digest, manifest_bytes.len() as u64, media.to_owned()))
    }

    /// Pull if needed, then return what the runtime needs.
    pub fn pull(&self, reference: &str, force: bool) -> Result<Materialised, Error> {
        let r = Reference::parse(reference).map_err(Error::Reference)?;
        self.prepare()?;

        let mut client = Client::for_reading(&r);

        // Step 4: the manifest or index, classified by what arrived.
        let (fetched, digest, _body) = client.manifest(&r)?;

        // Step 5: platform selection, if this was an index.
        let (manifest, manifest_digest) = match fetched {
            Fetched::Manifest(m) => (m, digest),
            Fetched::Index(idx) => {
                let d = registry::select_platform(
                    &idx,
                    "linux",
                    self.arch.as_deref().unwrap_or(std::env::consts::ARCH),
                )?;
                let m = client.manifest_by_digest(&r, &d.digest)?;
                (m, d.digest.clone())
            }
        };
        self.install(&mut client, &r, manifest, manifest_digest, force)
    }

    /// Everything after the manifest is known: the config, each layer
    /// verified and extracted, the tag. Blobs come from the store when
    /// they are already there, which for `load` is all of them.
    fn install(
        &self,
        client: &mut Client,
        r: &Reference,
        manifest: registry::Manifest,
        manifest_digest: String,
        force: bool,
    ) -> Result<Materialised, Error> {
        let image_dir = self.image_dir(&manifest_digest);
        let config_path = image_dir.join("config.json");

        // Step 7: the config blob. Its digest is the image ID.
        let config_bytes = self.blob(client, r, &manifest.config.digest)?;
        let config: ImageConfig =
            serde_json::from_slice(&config_bytes).map_err(|source| registry::Error::Parse {
                what: "the image config".into(),
                source,
            })?;

        // A single-manifest image has no index to choose from, so a named
        // platform is checked against what the config says it is. Without
        // this `--platform linux/amd64` quietly hands back an arm64 image.
        if let Some(want) = &self.arch {
            let got = serde_json::from_slice::<serde_json::Value>(&config_bytes)
                .ok()
                .and_then(|v| v["architecture"].as_str().map(registry::normalise_arch));
            let want = registry::normalise_arch(want);
            if got.as_ref().is_some_and(|g| *g != want) {
                return Err(registry::Error::NoPlatform {
                    os: "linux".into(),
                    arch: want,
                }
                .into());
            }
        }

        let userxattr = Self::userxattr();
        let mut layer_dirs = Vec::new();
        let mut report = extract::Report::default();

        for (i, layer) in manifest.layers.iter().enumerate() {
            let diff_id = config
                .rootfs
                .diff_ids
                .get(i)
                .cloned()
                .unwrap_or_else(|| layer.digest.clone());
            let dir = self.layer_dir(&diff_id, userxattr);
            if dir.exists() && !force {
                layer_dirs.push(dir);
                continue;
            }
            if dir.exists() {
                std::fs::remove_dir_all(&dir).map_err(io("removing a stale layer", &dir))?;
            }

            // A fresh, empty, per-attempt staging directory, committed by
            // rename only once the whole layer verified. A half-extracted
            // layer must never be visible under its content address.
            let staging = dir.with_extension("staging");
            let _ = std::fs::remove_dir_all(&staging);
            std::fs::create_dir_all(&staging)
                .map_err(io("creating a staging directory", &staging))?;

            // Both digests: the compressed one says these are the bytes we
            // asked for, the uncompressed one says they belong to this image.
            let bytes = self.blob(client, r, &layer.digest)?;
            // Gzipped from a registry; a saved archive may hold the tar
            // as it is. The bytes say which, whatever the label says.
            let plain: Box<dyn std::io::Read> = if bytes.starts_with(&[0x1f, 0x8b]) {
                Box::new(flate2::read::GzDecoder::new(&bytes[..]))
            } else {
                Box::new(&bytes[..])
            };
            let mut hashing = registry::HashingReader::new(plain);
            {
                let root = extract::SafeRoot::open(&staging)?;
                extract::apply_layer(
                    &root,
                    &mut hashing,
                    extract::Limits::default(),
                    userxattr,
                    &mut report,
                )?;
            }
            // The tar reader stops at the end-of-archive marker and leaves
            // the trailing padding unread, so drain before hashing.
            std::io::copy(&mut hashing, &mut std::io::sink())
                .map_err(io("draining the layer stream", "layer"))?;
            let actual = hashing.digest();
            if let Some(expected) = config.rootfs.diff_ids.get(i)
                && *expected != actual
            {
                let _ = std::fs::remove_dir_all(&staging);
                return Err(Error::DiffIdMismatch {
                    index: i,
                    expected: expected.clone(),
                    actual,
                });
            }
            if let Some(p) = dir.parent() {
                std::fs::create_dir_all(p).map_err(io("creating the layer directory", p))?;
            }
            std::fs::rename(&staging, &dir).map_err(io("committing a layer", &dir))?;
            layer_dirs.push(dir);
        }

        std::fs::create_dir_all(&image_dir)
            .map_err(io("creating the image directory", &image_dir))?;
        let mut f =
            std::fs::File::create(&config_path).map_err(io("writing the config", &config_path))?;
        f.write_all(&config_bytes)
            .map_err(io("writing the config", &config_path))?;

        // Kept so the image can be pushed, or built on and then pushed,
        // without being fetched again. Re-serialised rather than stored
        // verbatim: the bytes may have come from an index's platform
        // manifest, which arrives parsed. The digest therefore changes,
        // which is fine - a push PUTs the manifest and the registry
        // digests what it receives.
        let manifest_path = image_dir.join("manifest.json");
        if let Ok(bytes) = serde_json::to_vec_pretty(&manifest) {
            let _ = std::fs::write(&manifest_path, bytes);
        }

        self.record_tag(r, &manifest_digest, &self.arch_of(&config_bytes))?;

        self.materialise(&manifest_digest, &config, layer_dirs, report)
    }

    /// Write images out as one archive: an OCI image layout, with the
    /// `manifest.json` Docker's loader also reads beside it. The blobs
    /// are the ones a push would send, so nothing is recompressed.
    pub fn save(&self, references: &[String], out: impl Write) -> Result<(), Error> {
        fn add<W: Write>(tar: &mut tar::Builder<W>, name: &str, bytes: &[u8]) -> Result<(), Error> {
            let mut h = tar::Header::new_gnu();
            h.set_size(bytes.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_data(&mut h, name, bytes)
                .map_err(io("writing the archive", name))
        }
        let mut tar = tar::Builder::new(out);
        let mut written = std::collections::BTreeSet::new();
        let (mut index, mut legacy) = (Vec::new(), Vec::new());
        for reference in references {
            let r = Reference::parse(reference).map_err(Error::Reference)?;
            let none = || Error::NoSuchImage {
                reference: reference.clone(),
            };
            let digest =
                std::fs::read_to_string(self.tag_path(&r.store_key())).map_err(|_| none())?;
            let manifest_bytes = std::fs::read(self.image_dir(digest.trim()).join("manifest.json"))
                .map_err(|_| Error::NoManifest {
                    reference: reference.clone(),
                })?;
            let manifest: registry::Manifest =
                serde_json::from_slice(&manifest_bytes).map_err(|source| {
                    registry::Error::Parse {
                        what: "the stored manifest".into(),
                        source,
                    }
                })?;
            let in_archive = |d: &str| format!("blobs/sha256/{}", d.trim_start_matches("sha256:"));
            for d in manifest
                .layers
                .iter()
                .chain(std::iter::once(&manifest.config))
            {
                if written.insert(d.digest.clone()) {
                    let bytes = std::fs::read(self.blob_path(&d.digest)).map_err(|_| {
                        Error::MissingBlob {
                            digest: d.digest.clone(),
                        }
                    })?;
                    add(&mut tar, &in_archive(&d.digest), &bytes)?;
                }
            }
            let manifest_digest = sha256_hex(&manifest_bytes);
            if written.insert(manifest_digest.clone()) {
                add(&mut tar, &in_archive(&manifest_digest), &manifest_bytes)?;
            }
            let media = match manifest.media_type.as_str() {
                "" => "application/vnd.oci.image.manifest.v1+json",
                m => m,
            };
            index.push(serde_json::json!({
                "mediaType": media, "digest": manifest_digest, "size": manifest_bytes.len(),
                "annotations": {
                    "io.containerd.image.name": r.to_string(),
                    "org.opencontainers.image.ref.name": r.tag,
                },
            }));
            legacy.push(serde_json::json!({
                "Config": in_archive(&manifest.config.digest),
                "RepoTags": [r.to_string()],
                "Layers": manifest.layers.iter().map(|l| in_archive(&l.digest)).collect::<Vec<_>>(),
            }));
        }
        add(&mut tar, "oci-layout", br#"{"imageLayoutVersion":"1.0.0"}"#)?;
        let index = serde_json::json!({
            "schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": index,
        });
        add(&mut tar, "index.json", index.to_string().as_bytes())?;
        add(
            &mut tar,
            "manifest.json",
            serde_json::Value::Array(legacy).to_string().as_bytes(),
        )?;
        tar.finish().map_err(io("finishing the archive", "archive"))
    }

    /// The archive Docker wrote before it wrote OCI layouts: a
    /// `manifest.json` naming a config file and one plain tar a layer.
    /// Nothing in it carries a digest, so the digests are taken here,
    /// and what vouches for a layer is the config's own `diff_ids`,
    /// checked as each is extracted.
    fn load_legacy(&self, dir: &Path) -> Result<Vec<String>, Error> {
        let not_one = || {
            Error::Reference(
                "not an image archive: it has neither an index.json nor a manifest.json".into(),
            )
        };
        let listing = std::fs::read(dir.join("manifest.json")).map_err(|_| not_one())?;
        let listing: serde_json::Value = serde_json::from_slice(&listing).map_err(|_| not_one())?;
        // A name in the archive is a path under it and nowhere else.
        let inside = |name: &str| -> Result<Vec<u8>, Error> {
            let p = Path::new(name);
            let plain = p
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)));
            if !plain {
                return Err(Error::Reference(format!(
                    "{name:?} is not a path inside the archive"
                )));
            }
            let path = dir.join(p);
            // Nor a link out of it, which `tar` would have happily made.
            if std::fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file()) {
                return Err(Error::Reference(format!(
                    "{name:?} is not a file in the archive"
                )));
            }
            std::fs::read(&path).map_err(io("reading the archive", &path))
        };
        let keep = |bytes: &[u8], media: &str| -> Result<registry::Descriptor, Error> {
            let digest = sha256_hex(bytes);
            let to = self.blob_path(&digest);
            if !to.exists() {
                std::fs::write(&to, bytes).map_err(io("writing a blob", &to))?;
            }
            Ok(registry::Descriptor {
                media_type: media.into(),
                digest,
                size: bytes.len() as u64,
                platform: None,
            })
        };
        let mut loaded = Vec::new();
        for image in listing.as_array().into_iter().flatten() {
            let config = inside(image["Config"].as_str().unwrap_or(""))?;
            let wanted: Vec<String> = serde_json::from_slice::<serde_json::Value>(&config)
                .ok()
                .and_then(|c| serde_json::from_value(c["rootfs"]["diff_ids"].clone()).ok())
                .unwrap_or_default();
            let mut layers = Vec::new();
            for (i, l) in image["Layers"].as_array().into_iter().flatten().enumerate() {
                let name = l.as_str().unwrap_or("");
                let bytes = inside(name)?;
                // Checked here and not left to extraction, which skips
                // a layer the store already has - and would then never
                // look at what this archive calls that layer.
                let actual = if bytes.starts_with(&[0x1f, 0x8b]) {
                    let mut plain = Vec::new();
                    std::io::Read::read_to_end(
                        &mut flate2::read::GzDecoder::new(&bytes[..]),
                        &mut plain,
                    )
                    .map_err(io("reading a layer", name))?;
                    sha256_hex(&plain)
                } else {
                    sha256_hex(&bytes)
                };
                if wanted.get(i) != Some(&actual) {
                    return Err(Error::Reference(format!(
                        "layer {name} of the archive is not what its config says it is"
                    )));
                }
                layers.push(keep(&bytes, "application/vnd.oci.image.layer.v1.tar")?);
            }
            if layers.len() != wanted.len() {
                return Err(Error::Reference(
                    "the archive's config and its layers do not agree on how many there are".into(),
                ));
            }
            let manifest = registry::Manifest {
                schema_version: 2,
                media_type: "application/vnd.oci.image.manifest.v1+json".into(),
                config: keep(&config, "application/vnd.oci.image.config.v1+json")?,
                layers,
            };
            let digest = sha256_hex(&serde_json::to_vec(&manifest).unwrap_or_default());
            for tag in image["RepoTags"].as_array().into_iter().flatten() {
                let Some(name) = tag.as_str() else { continue };
                let r = Reference::parse(name).map_err(Error::Reference)?;
                let mut client = Client::for_reading(&r);
                self.install(&mut client, &r, manifest.clone(), digest.clone(), false)?;
                loaded.push(r.to_string());
            }
        }
        if loaded.is_empty() {
            return Err(Error::Reference("the archive names no images".into()));
        }
        Ok(loaded)
    }

    /// Take in the images of an unpacked OCI image layout, as `save`
    /// writes and as Docker 25 and later do. Every blob is checked
    /// against its digest before it is believed, exactly as if it had
    /// come from a registry: an archive is somebody else's bytes too.
    pub fn load(&self, dir: &Path) -> Result<Vec<String>, Error> {
        self.prepare()?;
        let blob = |digest: &str| -> Result<Vec<u8>, Error> {
            let hex = digest.trim_start_matches("sha256:");
            // A digest becomes a file name, so it is only ever hex.
            if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(Error::Reference(format!("{digest:?} is not a digest")));
            }
            let path = dir.join("blobs/sha256").join(hex);
            let bytes = std::fs::read(&path).map_err(|_| Error::MissingBlob {
                digest: digest.to_owned(),
            })?;
            if sha256_hex(&bytes) != format!("sha256:{hex}") {
                return Err(Error::Reference(format!(
                    "the archive's blob {digest} is not what its name says it is"
                )));
            }
            Ok(bytes)
        };
        let parse = |what: &str, bytes: &[u8]| {
            serde_json::from_slice::<serde_json::Value>(bytes).map_err(|source| {
                registry::Error::Parse {
                    what: what.to_owned(),
                    source,
                }
            })
        };
        let Ok(index) = std::fs::read(dir.join("index.json")) else {
            return self.load_legacy(dir);
        };
        let index = parse("the archive's index", &index)?;
        let mut loaded = Vec::new();
        for m in index["manifests"].as_array().into_iter().flatten() {
            let note = &m["annotations"];
            let Some(name) = note["io.containerd.image.name"]
                .as_str()
                .or(note["org.opencontainers.image.ref.name"].as_str())
            else {
                return Err(Error::Reference(
                    "an image in the archive has no name".into(),
                ));
            };
            let r = Reference::parse(name).map_err(Error::Reference)?;
            let mut digest = m["digest"].as_str().unwrap_or("").to_owned();
            let mut bytes = blob(&digest)?;
            // One level of indirection: an index of platforms, as a
            // multi-platform image is saved.
            if parse("a manifest in the archive", &bytes)?["manifests"].is_array() {
                let idx: registry::Index =
                    serde_json::from_slice(&bytes).map_err(|source| registry::Error::Parse {
                        what: "a platform index in the archive".into(),
                        source,
                    })?;
                let arch = self.arch.as_deref().unwrap_or(std::env::consts::ARCH);
                digest = registry::select_platform(&idx, "linux", arch)?
                    .digest
                    .clone();
                bytes = blob(&digest)?;
            }
            let manifest: registry::Manifest =
                serde_json::from_slice(&bytes).map_err(|source| registry::Error::Parse {
                    what: "a manifest in the archive".into(),
                    source,
                })?;
            for d in manifest
                .layers
                .iter()
                .chain(std::iter::once(&manifest.config))
            {
                // Checked even when the store has this blob already: an
                // archive that lies about one is refused, not excused
                // because the truth happened to be here.
                let bytes = blob(&d.digest)?;
                let to = self.blob_path(&d.digest);
                if !to.exists() {
                    std::fs::write(&to, bytes).map_err(io("writing a blob", &to))?;
                }
            }
            // Never asked for anything: every blob is in the store now.
            let mut client = Client::for_reading(&r);
            self.install(&mut client, &r, manifest, digest, false)?;
            loaded.push(r.to_string());
        }
        if loaded.is_empty() {
            return Err(Error::Reference("the archive holds no images".into()));
        }
        Ok(loaded)
    }

    fn materialise(
        &self,
        digest: &str,
        config: &ImageConfig,
        layers: Vec<PathBuf>,
        report: extract::Report,
    ) -> Result<Materialised, Error> {
        let c = config.config.clone().unwrap_or_default();
        Ok(Materialised {
            layers,
            diff_ids: config.rootfs.diff_ids.clone(),
            digest: digest.to_owned(),
            env: c.env.unwrap_or_default(),
            entrypoint: c.entrypoint.unwrap_or_default(),
            cmd: c.cmd.unwrap_or_default(),
            // An absent field and a present-but-empty one mean the same
            // thing — "not set" — and a surprising number of real images
            // write the empty string. `quay.io/podman/hello` is one, and
            // taking it literally produces `--user: "" is not a numeric
            // uid`, which blames the user for a field they never typed.
            working_dir: c.working_dir.filter(|s| !s.is_empty()),
            user: c.user.filter(|s| !s.is_empty()),
            healthcheck: c.healthcheck.and_then(Health::from_config),
            stop_signal: c.stop_signal.filter(|s| !s.is_empty()),
            on_build: c.on_build.unwrap_or_default(),
            volumes: c.volumes.unwrap_or_default().into_keys().collect(),
            report,
        })
    }

    /// A blob, from the store if we already verified it, else fetched.
    fn blob(&self, client: &mut Client, r: &Reference, digest: &str) -> Result<Vec<u8>, Error> {
        let path = self.blob_path(digest);
        if let Ok(bytes) = std::fs::read(&path) {
            // Re-verify on read. A store is a cache, and a cache that is
            // trusted without checking is an attacker's favourite place to
            // put something.
            if sha256_hex(&bytes) == digest {
                return Ok(bytes);
            }
            let _ = std::fs::remove_file(&path);
        }
        let bytes = client.blob(r, digest)?;
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).map_err(io("creating the blob directory", p))?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, &bytes).map_err(io("writing a blob", &tmp))?;
        std::fs::rename(&tmp, &path).map_err(io("committing a blob", &path))?;
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_name_is_an_image_a_platform() {
        let root =
            std::env::temp_dir().join(format!("rustainer-platform-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let host = Store::host_arch();
        let other = if host == "amd64" { "arm64" } else { "amd64" };
        let s = Store::new(&root);
        s.prepare().unwrap();
        let r = Reference::parse("alpine:3.21").unwrap();
        // A layer for them to be made of: an image with none is no image.
        std::fs::create_dir_all(s.layer_dir("sha256:11", Store::userxattr())).unwrap();
        for (digest, arch) in [("sha256:aa", host.as_str()), ("sha256:bb", other)] {
            std::fs::create_dir_all(s.image_dir(digest)).unwrap();
            let config =
                format!(r#"{{"architecture":"{arch}","rootfs":{{"diff_ids":["sha256:11"]}}}}"#);
            std::fs::write(s.image_dir(digest).join("config.json"), &config).unwrap();
            // Filed by what the image is, whatever store was asked.
            s.record_tag(&r, digest, &s.arch_of(config.as_bytes()))
                .unwrap();
        }
        let theirs = Store::new(&root).platform(Some(&format!("linux/{other}")));
        assert_eq!(s.local("alpine:3.21").unwrap().digest, "sha256:aa");
        assert_eq!(theirs.local("alpine:3.21").unwrap().digest, "sha256:bb");
        assert_eq!(s.list().unwrap(), [(r.store_key(), "sha256:aa".to_owned())]);
        assert_eq!(
            theirs.list().unwrap(),
            [(r.store_key(), "sha256:bb".to_owned())]
        );
        // This machine's tags are where they always were.
        assert!(root.join("tags").join(r.store_key()).exists());
        // Removing one leaves the other, name and all.
        theirs.remove("alpine:3.21").unwrap();
        assert!(theirs.local("alpine:3.21").is_none());
        assert_eq!(
            s.name_of(&r.store_key()).as_deref(),
            Some("docker.io/library/alpine:3.21")
        );
        // A store from before: another machine's image under this
        // machine's tag is not a hit.
        std::fs::write(root.join("tags").join(r.store_key()), "sha256:bb").unwrap();
        assert!(s.local("alpine:3.21").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_store_lays_itself_out_predictably() {
        let root = std::env::temp_dir().join("rustainer-store-test");
        let _ = std::fs::remove_dir_all(&root);
        let s = Store::new(&root);
        s.prepare().unwrap();
        assert!(root.join("blobs/sha256").is_dir());
        assert!(root.join("images").is_dir());
        assert!(root.join("tags").is_dir());
        assert_eq!(s.list().unwrap().len(), 0);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn removing_one_of_two_tags_for_an_image_leaves_the_other_usable() {
        let root = std::env::temp_dir().join(format!("rustainer-twins-{}", std::process::id()));
        let s = Store::new(&root);
        s.prepare().unwrap();
        std::fs::create_dir_all(s.image_dir("sha256:aa")).unwrap();
        std::fs::write(s.image_dir("sha256:aa").join("config.json"), "{}").unwrap();
        let origin = Reference::parse("alpine:3.21").unwrap();
        let mirror = Reference::parse("mirror.gcr.io/library/alpine:3.21").unwrap();
        s.record_tag(&origin, "sha256:aa", &Store::host_arch())
            .unwrap();
        s.record_tag(&mirror, "sha256:aa", &Store::host_arch())
            .unwrap();
        assert_eq!(
            s.name_of(&mirror.store_key()).as_deref(),
            Some("mirror.gcr.io/library/alpine:3.21"),
            "a key is lossy, so the spelling is kept beside it"
        );

        s.remove("mirror.gcr.io/library/alpine:3.21").unwrap();
        assert!(
            s.inspect(&origin.store_key()).is_some(),
            "the twin lost its record"
        );
        assert_eq!(s.name_of(&mirror.store_key()), None);
        s.remove("alpine:3.21").unwrap();
        assert!(
            !s.image_dir("sha256:aa").exists(),
            "the last tag takes the record with it"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_tag_key_is_filesystem_safe() {
        let r = Reference::parse("ghcr.io/owner/name:v1").unwrap();
        let k = r.store_key();
        assert!(!k.contains('/'), "{k}");
        assert!(!k.contains(':'), "{k}");
    }

    #[test]
    fn entrypoint_and_cmd_compose_the_way_the_spec_says() {
        let m = Materialised {
            layers: vec![],
            diff_ids: vec![],
            digest: "sha256:x".into(),
            env: vec![],
            entrypoint: vec!["/bin/sh".into(), "-c".into()],
            cmd: vec!["echo hi".into()],
            working_dir: None,
            user: None,
            healthcheck: None,
            stop_signal: None,
            on_build: vec![],
            volumes: vec![],
            report: extract::Report::default(),
        };
        assert_eq!(m.command(), vec!["/bin/sh", "-c", "echo hi"]);
    }

    #[test]
    fn a_healthcheck_is_read_the_way_images_write_it() {
        let h = |json: &str| Health::from_config(serde_json::from_str(json).unwrap());
        assert_eq!(
            h(r#"{"Test":["CMD-SHELL","curl -f localhost"],"Interval":5000000000,"Retries":0}"#),
            Some(Health {
                test: vec!["/bin/sh".into(), "-c".into(), "curl -f localhost".into()],
                interval: 5,
                retries: 3,
            })
        );
        assert_eq!(h(r#"{"Test":["CMD","/ok"]}"#).unwrap().interval, 30);
        assert_eq!(h(r#"{"Test":["NONE"]}"#), None);
        assert_eq!(h("{}"), None);
    }

    #[test]
    fn an_image_with_only_a_cmd_still_has_a_command() {
        let m = Materialised {
            layers: vec![],
            diff_ids: vec![],
            digest: "sha256:x".into(),
            env: vec![],
            entrypoint: vec![],
            cmd: vec!["/bin/sh".into()],
            working_dir: None,
            user: None,
            healthcheck: None,
            stop_signal: None,
            on_build: vec![],
            volumes: vec![],
            report: extract::Report::default(),
        };
        assert_eq!(m.command(), vec!["/bin/sh"]);
    }

    #[test]
    fn the_diff_id_error_explains_what_it_means() {
        let e = Error::DiffIdMismatch {
            index: 0,
            expected: "sha256:a".into(),
            actual: "sha256:b".into(),
        };
        let s = e.to_string();
        assert!(s.contains("does not belong to this image"), "{s}");
    }
}
