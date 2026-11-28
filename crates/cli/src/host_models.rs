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

/// Start the server the way a desktop application is started, and
/// return its pid; `None` if that is not possible here.
///
/// On a Mac, how fast a process runs is partly a matter of who started
/// it. The system gives a launched application - and whatever it runs -
/// steadier use of the fast cores and of the GPU's queue than it gives
/// the child of a terminal. Measured with one server binary, one model
/// and one prompt: 160 tokens a second as a plain child, 205 as a child
/// that asks for an interactive class and a foreground role, 250 when
/// LaunchServices starts it - which is how Docker's own runner comes to
/// do 240. Nothing a process can ask for itself closes that gap; being
/// launched as an application does.
///
/// So a bundle is written beside the model's record: an `Info.plist`
/// that says "an agent, with no Dock icon or menu bar", and a two-line
/// script that notes its pid and becomes the server. `open` starts it.
/// Not available without a desktop session - over ssh, in CI - which is
/// what the `None` is for.
#[cfg(target_vendor = "apple")]
fn launch_as_app(
    rec: &Path,
    server: &Path,
    args: &[std::ffi::OsString],
    log: &Path,
) -> Option<i32> {
    use std::os::unix::fs::PermissionsExt;
    // Single quotes, with any in the path closed, escaped and reopened.
    let quoted = |p: &Path| format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"));
    let app = rec.with_extension("app");
    let pidfile = rec.with_extension("pid");
    let _ = std::fs::remove_file(&pidfile);
    std::fs::create_dir_all(app.join("Contents/MacOS")).ok()?;
    let name = rec.file_name()?.to_string_lossy().into_owned();
    std::fs::write(
        app.join("Contents/Info.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>run</string>
<key>CFBundleIdentifier</key><string>dev.rustainer.model.{name}</string>
<key>CFBundleName</key><string>rustainer model server</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>LSUIElement</key><true/>
</dict></plist>
"#
        ),
    )
    .ok()?;
    let script = app.join("Contents/MacOS/run");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho $$ > {}\nexec {} \"$@\"\n",
            quoted(&pidfile),
            quoted(server)
        ),
    )
    .ok()?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).ok()?;
    // -n: a new instance even if one model is already being served.
    // -g: do not bring anything to the front.
    let started = std::process::Command::new("/usr/bin/open")
        .args(["-n", "-g"])
        .arg(&app)
        .arg("--stdout")
        .arg(log)
        .arg("--stderr")
        .arg(log)
        .arg("--args")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !started {
        return None;
    }
    // The script writes its pid as its first act; give it a moment to.
    for _ in 0..40 {
        if let Some(pid) = std::fs::read_to_string(&pidfile)
            .ok()
            .and_then(|t| t.trim().parse::<i32>().ok())
        {
            return Some(pid);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

#[cfg(not(target_vendor = "apple"))]
fn launch_as_app(_: &Path, _: &Path, _: &[std::ffi::OsString], _: &Path) -> Option<i32> {
    None
}

/// Start the server as an ordinary child of this command.
fn launch_as_child(server: &Path, args: &[std::ffi::OsString], log_path: &Path) -> Result<i32> {
    let log = std::fs::File::create(log_path)?;
    let mut command = std::process::Command::new(server);
    command.args(args);
    // A group of its own, so the terminal's Ctrl-C and the end of this
    // command are not the end of the server.
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    // The next best thing to being launched as an application: ask for
    // the interactive class and a foreground role. Set in the child
    // between fork and exec; they survive the exec and are inherited by
    // every thread the server starts.
    #[cfg(target_vendor = "apple")]
    // SAFETY: the closure runs in the forked child and makes two calls
    // that only change attributes of that process.
    unsafe {
        unsafe extern "C" {
            fn task_policy_set(task: u32, flavor: u32, info: *const i32, count: u32) -> i32;
        }
        const TASK_CATEGORY_POLICY: u32 = 1;
        const TASK_FOREGROUND_APPLICATION: i32 = 1;
        std::os::unix::process::CommandExt::pre_exec(&mut command, || {
            libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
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
    let child = command
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
        .with_context(|| format!("starting {}", server.display()))?;
    Ok(child.id() as i32)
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
            let mut args: Vec<std::ffi::OsString> = vec!["-m".into(), path.clone().into()];
            args.extend(["--host", "127.0.0.1", "--port"].map(Into::into));
            args.push(port.to_string().into());
            // Every layer on the GPU unless told otherwise: more than
            // any model has, which the server reads as "all of them".
            args.extend(["--n-gpu-layers", if cpu { "0" } else { "999" }].map(Into::into));
            args.extend(server_args.iter().map(Into::into));

            // As an application if the system will have it, as a plain
            // child if not. See `launch_as_app` for why it matters.
            let pid = match launch_as_app(&rec, &server, &args, &log_path) {
                Some(pid) => pid,
                None => launch_as_child(&server, &args, &log_path)?,
            };
            std::fs::write(&rec, format!("{pid} {port}"))?;
            let base = format!("http://127.0.0.1:{port}");
            // Loading is reading the whole file; allow a large one time.
            for _ in 0..600 {
                if model::ready(&base) {
                    println!("serving {m} at {base}/v1");
                    return Ok(());
                }
                // SAFETY: signal 0 only asks whether the process exists.
                if unsafe { libc::kill(pid, 0) } != 0 {
                    let _ = std::fs::remove_file(&rec);
                    bail!(
                        "the model server exited while loading. {} has why.",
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
