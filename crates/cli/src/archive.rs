//! `save`, `load` and `commit`: images that did not come from a registry
//! or a Dockerfile.
//!
//! `save` writes an OCI image layout as a tar, with the `manifest.json`
//! Docker's loader reads beside it; `load` takes one in, from here or
//! from Docker 25 or later. `commit` makes an image of a container: its
//! writable layer becomes one more layer on the image it was started
//! from, which is all a container ever was.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::Args;
use rustainer_core::state::{Paths, State, Status};
use rustainer_core::supervise::Config;
use rustainer_image::Store;

#[derive(Args)]
pub struct SaveArgs {
    /// Write to this file instead of standard output.
    #[arg(short, long)]
    output: Option<PathBuf>,
    /// The images to save.
    #[arg(required = true)]
    images: Vec<String>,
}

#[derive(Args)]
pub struct LoadArgs {
    /// Read from this file instead of standard input.
    #[arg(short, long)]
    input: Option<PathBuf>,
}

#[derive(Args)]
pub struct CommitArgs {
    /// The container whose changes become the image's top layer.
    container: String,
    /// The name to give the image.
    image: String,
}

pub fn cmd_save(a: SaveArgs) -> Result<ExitCode> {
    let store = Store::new(Store::default_root());
    match &a.output {
        Some(path) => {
            let f = std::fs::File::create(path)
                .with_context(|| format!("creating {}", path.display()))?;
            store.save(&a.images, std::io::BufWriter::new(f))?;
        }
        None => {
            use std::io::IsTerminal;
            if std::io::stdout().is_terminal() {
                bail!("refusing to write an archive to a terminal; use -o FILE or redirect");
            }
            store.save(&a.images, std::io::stdout().lock())?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub fn cmd_load(a: LoadArgs) -> Result<ExitCode> {
    let store = Store::new(Store::default_root());
    // Unpacked inside the store's own tree, and gone however this ends.
    let dir = Store::default_root()
        .join("build")
        .join(format!("load-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let done = (|| {
        // `unpack` keeps every member inside `dir`, whatever it is named.
        match &a.input {
            Some(path) => tar::Archive::new(
                std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?,
            )
            .unpack(&dir),
            None => tar::Archive::new(std::io::stdin().lock()).unpack(&dir),
        }
        .context("unpacking the archive")?;
        Ok::<_, anyhow::Error>(store.load(&dir)?)
    })();
    let _ = std::fs::remove_dir_all(&dir);
    for name in done? {
        println!("Loaded image: {name}");
    }
    Ok(ExitCode::SUCCESS)
}

pub fn cmd_commit(paths: &Paths, a: CommitArgs) -> Result<ExitCode> {
    let id = &a.container;
    let cfg = Config::load(paths, id).with_context(|| format!("no such container: {id}"))?;
    let store = Store::new(Store::default_root());
    // The image it was started from is the one whose layers it runs on.
    let base = store
        .list()?
        .into_iter()
        .filter_map(|(key, _)| store.name_of(&key))
        .find_map(|name| {
            let image = store.local(&name)?;
            let same = image.layers.len() == cfg.layers.len()
                && image
                    .layers
                    .iter()
                    .zip(&cfg.layers)
                    .all(|(a, b)| a.as_os_str() == b.as_str());
            same.then_some((name, image))
        });
    let Some((base_name, base)) = base else {
        bail!(
            "{id} does not run on an image in the store (it was started from a directory, \
             or with extra layers, or its image has been removed), so there is nothing to \
             add its changes to"
        );
    };
    let manifest = store
        .manifest_for(&base_name)
        .with_context(|| format!("{base_name} has no stored manifest"))?;
    let upper = cfg
        .overlay_dir
        .as_ref()
        .map_or_else(|| paths.dir(id), PathBuf::from)
        .join("upper");

    // A copy, because the container keeps its layer. Taken while the
    // container stands still, where it can be made to: a file half
    // written is half written in the image for good.
    let staging = Store::default_root()
        .join("build")
        .join(format!("commit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)?;
    let init = State::load(paths, id)
        .ok()
        .filter(|s| s.observed_status() == Status::Running)
        .and_then(|s| s.init_pid);
    let frozen = init.filter(|p| {
        !rustainer_core::cgroup::frozen(*p, id)
            && rustainer_core::cgroup::freeze(*p, id, true).is_ok()
    });
    // ponytail: `cp -a`, as everywhere a tree is copied here.
    let copied = std::process::Command::new("cp")
        .arg("-a")
        .arg(upper.join("."))
        .arg(&staging)
        .status();
    if let Some(p) = frozen {
        let _ = rustainer_core::cgroup::freeze(p, id, false);
    }
    if !copied.context("running cp")?.success() {
        let _ = std::fs::remove_dir_all(&staging);
        bail!("could not copy what {id} has written");
    }

    let made = (|| {
        let (diff_id, tar) = crate::build::seal_layer(&staging)?;
        let mut diff_ids = base.diff_ids.clone();
        diff_ids.push(diff_id.clone());
        let config = serde_json::json!({
            "architecture": match std::env::consts::ARCH {
                "x86_64" => "amd64",
                "aarch64" => "arm64",
                other => other,
            },
            "os": "linux",
            "config": {
                "Env": base.env, "Cmd": base.cmd, "Entrypoint": base.entrypoint,
                "WorkingDir": base.working_dir.clone().unwrap_or_default(),
                "User": base.user.clone().unwrap_or_default(),
                "Labels": store.labels(&base_name),
                "StopSignal": base.stop_signal.clone().unwrap_or_default(),
            },
            "rootfs": { "type": "layers", "diff_ids": diff_ids },
        });
        let config_bytes = serde_json::to_vec_pretty(&config)?;
        Ok::<_, anyhow::Error>(store.adopt(
            &manifest.layers,
            &[(diff_id, staging.clone(), tar)],
            &config_bytes,
            &a.image,
        )?)
    })();
    let _ = std::fs::remove_dir_all(&staging);
    let digest = made.with_context(|| format!("committing {id} as {}", a.image))?;
    rustainer_core::events::record(
        paths,
        "commit",
        id,
        serde_json::json!({ "image": a.image, "digest": digest }),
    );
    println!("{digest}");
    Ok(ExitCode::SUCCESS)
}
