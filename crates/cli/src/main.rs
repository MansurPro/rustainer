//! One binary, two shapes.
//!
//! On Linux this is the container engine: see `linux`. Anywhere else
//! there is no kernel to make containers with, and the one thing this
//! project does that does not need one is serve a model - which on a
//! Mac is also the only way to do it well, because the GPU belongs to
//! the host and no Linux VM on it can reach it. So elsewhere the binary
//! has the `model` commands and nothing else: see `host_models`.

#[cfg(target_os = "linux")]
mod archive;
#[cfg(target_os = "linux")]
mod build;
#[cfg(target_os = "linux")]
mod cdi;
#[cfg(target_os = "linux")]
mod compose;
#[cfg(target_os = "linux")]
mod cp;
#[cfg(target_os = "linux")]
mod dockerfile;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod stack;
#[cfg(target_os = "linux")]
mod subids;

#[cfg(not(target_os = "linux"))]
mod host_models;

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    {
        linux::main()
    }
    #[cfg(not(target_os = "linux"))]
    {
        host_models::main()
    }
}
