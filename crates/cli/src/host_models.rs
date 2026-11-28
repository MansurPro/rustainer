//! Serving a model on a machine that cannot make containers.
//!
//! Everywhere but Linux, and above all on a Mac. There the fast way to
//! run a model is on the host: the GPU is the host's, and a Linux VM
//! on it has no device through which to reach one. So the same `model`
//! commands exist here and do the same things, with one difference in
//! how: the server is `llama-server` running as an ordinary process of
//! this user, not inside a container. Same model store, same files,
//! same OpenAI-compatible API on the same port.
//!
//! The server itself is not shipped or fetched. It is looked for on
//! `PATH` (`brew install llama.cpp` puts it there), or named with
//! `--server` or `RUSTAINER_LLAMA_SERVER`.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use rustainer_image::{Reference, model};

#[derive(Parser)]
#[command(
    name = "rustainer",
    version,
    about = "Containers need Linux. On this machine: the model commands, run on the host."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Pull, serve and ask language models.
    #[command(subcommand)]
    Model(ModelCmd),
}

#[derive(Subcommand)]
enum ModelCmd {
    /// Download a model: `rustainer model pull ai/smollm2:360M-Q4_K_M`.
    Pull { model: String },
    /// The models on disk, and whether each is being served.
    Ls,
    /// Delete a model's file (and stop its server).
    Rm { model: String },
    /// Serve a model. Pulls it first if it is not here.
    Run {
        model: String,
        /// The local port for the OpenAI-compatible API.
        #[arg(long, default_value_t = 12434)]
        port: u16,
        /// The `llama-server` to run, when it is not on PATH.
        #[arg(long)]
        server: Option<PathBuf>,
        /// Keep the model off the GPU.
        #[arg(long)]
        cpu: bool,
        /// Anything after `--` is passed to the server as it is.
        #[arg(last = true)]
        server_args: Vec<String>,
    },
    /// Stop serving a model. Its file is kept.
    Stop { model: String },
    /// Ask a running model one question and print the answer.
    Ask { model: String, prompt: String },
}

pub fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("rustainer: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Where models are kept: the same place the Linux build keeps them.
fn root() -> PathBuf {
    if let Some(v) = std::env::var_os("RUSTAINER_IMAGE_ROOT") {
        return PathBuf::from(v);
    }
    match std::env::var_os("HOME") {
        Some(h) => PathBuf::from(h).join(".local/share/rustainer"),
        None => PathBuf::from("/tmp/rustainer-images"),
    }
}

fn parse(m: &str) -> Result<Reference> {
    Reference::parse(m).map_err(|e| anyhow::anyhow!("{m}: {e}"))
}

/// One record per model being served: `<pid> <port>`.
fn record(root: &Path, r: &Reference) -> PathBuf {
    let slug: String = format!("{}-{}", r.name, r.tag)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    root.join("model-servers").join(slug)
}

/// `(pid, port)` of the server for a model, if one is still running.
fn serving(root: &Path, r: &Reference) -> Option<(i32, u16)> {
    let text = std::fs::read_to_string(record(root, r)).ok()?;
    let (pid, port) = text.trim().split_once(' ')?;
    let (pid, port): (i32, u16) = (pid.parse().ok()?, port.parse().ok()?);
    // Signal 0 asks only whether there is such a process to signal.
    // SAFETY: `kill` with signal 0 has no effect on the process.
    (pid > 0 && unsafe { libc::kill(pid, 0) } == 0).then_some((pid, port))
}

fn stop(root: &Path, r: &Reference) {
    if let Some((pid, _)) = serving(root, r) {
        // SAFETY: the pid is one this program recorded for its own child.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        for _ in 0..50 {
            // SAFETY: as above.
            if unsafe { libc::kill(pid, 0) } != 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let _ = std::fs::remove_file(record(root, r));
}

fn find_server(named: Option<PathBuf>) -> Result<PathBuf> {
    let named = named.or_else(|| std::env::var_os("RUSTAINER_LLAMA_SERVER").map(PathBuf::from));
    if let Some(p) = named {
        if p.is_file() {
            return Ok(p);
        }
        bail!("{} is not a file", p.display());
    }
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|dir| dir.join("llama-server"))
        .find(|p| p.is_file())
        .context(
            "no `llama-server` on PATH. It is llama.cpp's server: `brew install llama.cpp` \
             provides it, or name one with --server or RUSTAINER_LLAMA_SERVER",
        )
}

fn run(cli: Cli) -> Result<()> {
    let Command::Model(cmd) = cli.command;
    let root = root();
    match cmd {
        ModelCmd::Pull { model: m } => {
            let (path, _) = model::pull(&root, &parse(&m)?).map_err(|e| anyhow::anyhow!(e))?;
            println!("{}", path.display());
        }
        ModelCmd::Ls => {
            for (name, bytes) in model::list(&root) {
                let state = match serving(&root, &parse(&name)?) {
                    Some((_, port)) => format!("serving on {port}"),
                    None => String::new(),
                };
                println!("{name}\t{bytes}\t{state}");
            }
        }
        ModelCmd::Stop { model: m } => {
            stop(&root, &parse(&m)?);
            println!("{m}");
        }
        ModelCmd::Rm { model: m } => {
            let r = parse(&m)?;
            stop(&root, &r);
            let path = model::path(&root, &r);
            std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            println!("{m}");
        }
        ModelCmd::Ask { model: m, prompt } => {
            let (_, port) = serving(&root, &parse(&m)?)
                .with_context(|| format!("{m} is not being served; `rustainer model run {m}`"))?;
            let answer = model::ask(&format!("http://127.0.0.1:{port}"), &prompt)
                .map_err(|e| anyhow::anyhow!(e))?;
            println!("{answer}");
        }
        ModelCmd::Run {
            model: m,
            port,
            server,
            cpu,
            server_args,
        } => {
            let r = parse(&m)?;
            if let Some((_, port)) = serving(&root, &r) {
                println!("{m} is already being served at http://127.0.0.1:{port}/v1");
                return Ok(());
            }
            let server = find_server(server)?;
            let (path, _) = model::pull(&root, &r).map_err(|e| anyhow::anyhow!(e))?;
            let rec = record(&root, &r);
            std::fs::create_dir_all(rec.parent().expect("has a parent"))?;
            let log_path = rec.with_extension("log");
            let log = std::fs::File::create(&log_path)?;
            let mut command = std::process::Command::new(&server);
            command
                .arg("-m")
                .arg(&path)
                .args(["--host", "127.0.0.1", "--port", &port.to_string()]);
            // Every layer on the GPU unless told otherwise: more than
            // any model has, which the server reads as "all of them".
            command.args(["--n-gpu-layers", if cpu { "0" } else { "999" }]);
            command.args(&server_args);
            // A group of its own, so the terminal's Ctrl-C and the end
            // of this command are not the end of the server.
            std::os::unix::process::CommandExt::process_group(&mut command, 0);
            // macOS decides which cores a process may have, how readily,
            // and how its GPU work is queued, by two things a process
            // started from a shell does not have: an interactive
            // quality-of-service class and a foreground role. Measured
            // on a small model, the same server binary does about 160
            // tokens a second without them, 206 with both, and 240
            // when a desktop app launches it. This is a server somebody
            // is waiting on, so it asks for both. They are set in the
            // child between fork and exec, survive the exec, and are
            // inherited by every thread the server starts.
            #[cfg(target_vendor = "apple")]
            // SAFETY: the closure runs in the forked child and makes
            // two calls that only change attributes of that process.
            unsafe {
                unsafe extern "C" {
                    fn task_policy_set(task: u32, flavor: u32, info: *const i32, count: u32)
                    -> i32;
                }
                const TASK_CATEGORY_POLICY: u32 = 1;
                const TASK_FOREGROUND_APPLICATION: i32 = 1;
                std::os::unix::process::CommandExt::pre_exec(&mut command, || {
                    libc::pthread_set_qos_class_self_np(
                        libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
                        0,
                    );
                    #[allow(deprecated)]
                    task_policy_set(
                        libc::mach_task_self(),
                        TASK_CATEGORY_POLICY,
                        &TASK_FOREGROUND_APPLICATION,
                        1,
                    );
                    Ok(())
                });
            }
            let mut child = command
                .stdin(std::process::Stdio::null())
                .stdout(log.try_clone()?)
                .stderr(log)
                .spawn()
                .with_context(|| format!("starting {}", server.display()))?;
            std::fs::write(&rec, format!("{} {port}", child.id()))?;
            let base = format!("http://127.0.0.1:{port}");
            // Loading is reading the whole file; allow a large one time.
            for _ in 0..600 {
                if model::ready(&base) {
                    println!("serving {m} at {base}/v1");
                    return Ok(());
                }
                if let Ok(Some(status)) = child.try_wait() {
                    let _ = std::fs::remove_file(&rec);
                    bail!(
                        "the model server exited while loading ({status}). {} has why.",
                        log_path.display()
                    );
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            bail!(
                "the model was not loaded in five minutes; see {}",
                log_path.display()
            );
        }
    }
    Ok(())
}
